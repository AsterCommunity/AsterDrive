#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use super::{READY_STORAGE_UNAVAILABLE_MESSAGE, follower_ready, ready};
use crate::config::{Config, DatabaseConfig, RuntimeConfig};
use crate::runtime::PrimaryAppState;
use crate::services::mail::sender;
use crate::storage::{DriverRegistry, PolicySnapshot};
use actix_web::{body, http::StatusCode, web};
use aster_drive_model::entities::{
    storage_policy_group, storage_policy_group_rule, storage_policy_group_rule_target,
};
use aster_drive_model::types::UserRole;
use aster_drive_storage::{BlobMetadata, StorageDriver};
use aster_forge_cache as cache;
use aster_forge_cache::{CacheBackend, CacheConfig, CacheError, cache_backend_forward};
use aster_forge_metrics::ObservabilityConfig;
use async_trait::async_trait;
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::AsyncRead;

#[cfg(feature = "metrics")]
macro_rules! metrics_app {
    ($provider:expr, $auth:expr, $config:expr) => {
        actix_web::test::init_service(
            actix_web::App::new()
                .app_data(web::Data::new($provider))
                .app_data($auth)
                .service(super::primary_routes(&$config)),
        )
        .await
    };
}

#[test]
fn logging_health_degrades_on_non_zero_sink_counters() {
    let healthy = crate::runtime::LoggingHealth::default();
    assert!(super::check_logging_health(&healthy).is_ok());

    let dropped = crate::runtime::LoggingHealth::new(|| aster_forge_logging::SinkHealth {
        dropped_lines: 1,
        write_errors: 0,
    });
    assert_eq!(
        super::check_logging_health(&dropped)
            .expect_err("dropped log lines must degrade readiness")
            .dropped_lines,
        1
    );

    let write_errors = crate::runtime::LoggingHealth::new(|| aster_forge_logging::SinkHealth {
        dropped_lines: 0,
        write_errors: 2,
    });
    assert_eq!(
        super::check_logging_health(&write_errors)
            .expect_err("refused log writes must degrade readiness")
            .write_errors,
        2
    );
}

#[actix_web::test]
async fn ready_returns_503_when_logging_sink_reports_losses() {
    let mut state = build_test_state(None).await;
    state.logging_health = crate::runtime::LoggingHealth::new(|| aster_forge_logging::SinkHealth {
        dropped_lines: 1,
        write_errors: 0,
    });

    let response = ready(web::Data::new(state.clone())).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "config.error");
    assert_eq!(payload["msg"], super::READY_LOGGING_UNAVAILABLE_MESSAGE);

    let response = follower_ready(web::Data::new(state.follower_view())).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["msg"], super::READY_LOGGING_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn metrics_endpoint_requires_both_compiled_capability_and_explicit_enable() {
    use actix_web::{App, test};
    for routes in [super::primary_routes, super::follower_routes] {
        let config = ObservabilityConfig::default();
        let app = test::init_service(App::new().service(routes(&config))).await;
        assert_eq!(
            test::call_service(
                &app,
                test::TestRequest::get().uri("/health/metrics").to_request()
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            test::call_service(&app, test::TestRequest::get().uri("/health").to_request())
                .await
                .status(),
            StatusCode::OK
        );
        #[cfg(not(feature = "metrics"))]
        {
            let mut explicit = config;
            explicit.prometheus.enabled = true;
            let app = test::init_service(App::new().service(routes(&explicit))).await;
            assert_eq!(
                test::call_service(
                    &app,
                    test::TestRequest::get().uri("/health/metrics").to_request()
                )
                .await
                .status(),
                StatusCode::NOT_FOUND
            );
        }
    }
}

#[derive(Clone, Default)]
struct ProbeDriver {
    fail_ready: bool,
    ready_calls: Arc<AtomicUsize>,
    put_calls: Arc<AtomicUsize>,
    delete_calls: Arc<AtomicUsize>,
}

struct FakeCache {
    inner: cache::MemoryCache,
    backend_name: &'static str,
    healthy: bool,
}

impl FakeCache {
    fn new(backend_name: &'static str, healthy: bool) -> Self {
        Self {
            inner: cache::MemoryCache::new(300, cache::CacheMetrics::disabled()),
            backend_name,
            healthy,
        }
    }
}

#[async_trait]
impl CacheBackend for FakeCache {
    cache_backend_forward!(
        inner;
        except backend_name, scope, health_check, check_gcra_support, gcra_acquire
    );

    fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    fn scope(&self) -> cache::CacheScope {
        if self.backend_name == "redis" {
            cache::CacheScope::Shared
        } else {
            cache::CacheScope::Process
        }
    }

    async fn health_check(&self) -> cache::Result<()> {
        if self.healthy {
            Ok(())
        } else {
            Err(CacheError::InvalidConfiguration {
                field: "backend",
                problem: cache::CacheConfigProblem::UnknownBackend,
            })
        }
    }

    async fn check_gcra_support(
        &self,
        _eviction: cache::RedisEvictionPolicy,
    ) -> std::result::Result<(), cache::GcraStartupError> {
        Err(cache::GcraStartupError::Unsupported)
    }

    async fn gcra_acquire(
        &self,
        _ready: &cache::GcraReady,
        _key: &str,
        _limit: cache::GcraLimit,
        _clock: &dyn aster_forge_utils::time::TimeSource,
        _fallback: cache::GcraFallback,
    ) -> std::result::Result<cache::GcraOutcome, cache::GcraError> {
        Err(cache::GcraError::Unsupported)
    }
}

impl ProbeDriver {
    fn healthy() -> Self {
        Self::default()
    }

    fn failing() -> Self {
        Self {
            fail_ready: true,
            ..Self::default()
        }
    }
}

#[async_trait]
impl StorageDriver for ProbeDriver {
    async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        Ok(path.to_string())
    }

    async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    async fn get_stream(
        &self,
        _path: &str,
    ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
        Ok(Box::new(tokio::io::empty()))
    }

    async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
        Ok(false)
    }

    async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
        Ok(BlobMetadata {
            size: 0,
            content_type: None,
        })
    }

    async fn readiness_check(&self) -> aster_drive_storage::Result<()> {
        self.ready_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_ready {
            Err(aster_drive_storage::StorageError::new(
                aster_drive_storage::StorageErrorKind::Transient,
                "readiness probe failed",
            ))
        } else {
            Ok(())
        }
    }
}

async fn build_test_state(driver: Option<ProbeDriver>) -> PrimaryAppState {
    let db = crate::db::connect_with_metrics(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("health test db should connect");
    crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db).await;

    let driver_registry =
        Arc::new(DriverRegistry::noop().expect("built-in storage connector registry"));
    let now = crate::test_support::test_now();
    let policy_group_id = if let Some(driver) = driver.clone() {
        let mut policy = crate::storage::connectors::test_support::local_policy("");
        policy.name = "Default Policy".to_string();
        policy.is_default = true;
        policy.chunk_size = 5_242_880;
        policy.created_at = now;
        policy.updated_at = now;
        let policy = policy
            .into_active_model()
            .insert(&db)
            .await
            .expect("health test policy should insert");
        driver_registry.insert_for_test(policy.id, Arc::new(driver));
        let group = storage_policy_group::ActiveModel {
                name: Set("Default Policy Group".to_string()),
                description: Set(String::new()),
                is_enabled: Set(true),
                is_default: Set(true),
                admission_config: Set(serde_json::to_string(&crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(crate::services::storage_policy::policy::placement::StorageAdmissionConstraints::default())).unwrap()),
                upload_execution_preference: Set("automatic".to_string()),
                routing_revision: Set(1),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&db)
            .await
            .expect("health test policy group should insert");
        let rule = storage_policy_group_rule::ActiveModel {
            group_id: Set(group.id),
            name: Set("Default Rule".to_string()),
            description: Set(String::new()),
            priority: Set(1),
            is_enabled: Set(true),
            matcher: Set(serde_json::to_string(
                &crate::services::storage_policy::policy::placement::PlacementPayloadEnvelope::new(
                    crate::services::storage_policy::policy::placement::PlacementMatcher::default(),
                ),
            )
            .unwrap()),
            selection_mode: Set("first_available".to_string()),
            unavailable_behavior: Set("reject".to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("health test policy rule should insert");
        storage_policy_group_rule_target::ActiveModel {
            rule_id: Set(rule.id),
            policy_id: Set(policy.id),
            weight: Set(100),
            accepting_new_writes: Set(true),
            stable_order: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("health test policy target should insert");
        Some(group.id)
    } else {
        None
    };

    let policy_snapshot = Arc::new(PolicySnapshot::new());
    policy_snapshot
        .reload(&db, driver_registry.connectors())
        .await
        .expect("health test policy snapshot should reload");

    let runtime_config = Arc::new(RuntimeConfig::new());
    let cache = cache::create_cache(
        &CacheConfig::default(),
        cache::CacheBackendFailurePolicy::FallbackToMemory,
        cache::CacheMetrics::disabled(),
    )
    .await
    .expect("health test memory cache should build");
    let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
        crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
    );
    let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
    let mail_sender = sender::runtime_sender(runtime_config.clone());
    let outbox_dispatcher = forge_stores.mail_outbox(runtime_config.clone(), mail_sender.clone());

    let state = PrimaryAppState {
        audit_writer: forge_stores.audit_writer.clone(),
        clock: forge_stores.clock.clone(),
        audit_store: forge_stores.audit_store.clone(),
        account_store: forge_stores.account_store.clone(),
        account_kernel: forge_stores
            .account_kernel(
                &db,
                runtime_config.clone(),
                Config::default(),
                cache.clone(),
                &outbox_dispatcher,
            )
            .await,
        audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
        logging_health: Default::default(),
        logging_sink_baseline: Default::default(),
        system_config: forge_stores.system_config.clone(),
        runtime_lease_store: forge_stores.runtime_lease_store.clone(),
        scheduled_task_store: forge_stores.scheduled_task_store.clone(),
        mail_outbox_store: forge_stores.mail_outbox_store.clone(),
        mail_outbox: outbox_dispatcher,
        task_queue: forge_stores.task_queue.clone(),
        db_handles: aster_forge_db::DbHandles::single(db),
        driver_registry,
        runtime_config: runtime_config.clone(),
        policy_snapshot,
        config: Arc::new(Config::default()),
        cache,
        config_sync: aster_forge_config::system::ConfigSyncRuntime::disabled(
            crate::services::ops::config::runtime::CONFIG_RELOAD_NAMESPACE,
            aster_forge_utils::id::RuntimeId::generate(),
        ),
        metrics: aster_drive_metrics::NoopMetrics::arc(),
        mail_sender,
        storage_change_bus,
        storage_event_streams: Default::default(),
        remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
    };
    let admin = crate::runtime::test_support::create_test_account(
        &state,
        "healthadmin",
        "health-admin@example.com",
    )
    .await
    .expect("health test administrator should be created");
    crate::runtime::test_support::update_test_account_profile(&state, admin.id, |profile| {
        profile.role = Set(UserRole::Admin);
        profile.policy_group_id = Set(policy_group_id);
    })
    .await
    .expect("health test administrator profile should update");
    state
}

fn configure_cluster(state: &mut PrimaryAppState) {
    let mut config = state.config.as_ref().clone();
    config.deployment.profile = crate::config::DeploymentProfile::Cluster;
    config.cache.backend = "redis".to_string();
    config.cache.endpoint = "redis://cache.test:6379/0".into();
    state.config = Arc::new(config);
    state.cache = Arc::new(FakeCache::new("redis", true));
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn readiness_metric_matches_both_role_endpoints_and_dependency_failures() {
    use aster_drive_model::entities::master_binding;
    use aster_drive_model::types::ResolvedRemoteTransport;
    use aster_forge_metrics::MetricsProvider;
    use std::time::Duration;

    for follower in [false, true] {
        for failure in ["none", "database", "cache", "storage"] {
            let driver = if failure == "storage" {
                ProbeDriver::failing()
            } else {
                ProbeDriver::healthy()
            };
            let mut state = build_test_state(Some(driver)).await;
            let provider = MetricsProvider::builder()
                .with_prometheus()
                .unwrap()
                .build()
                .unwrap();
            state.metrics = aster_drive_metrics::create_metrics_recorder(provider.clone()).unwrap();
            let follower_binding_id = if follower {
                let now = crate::test_support::test_now();
                let binding = master_binding::ActiveModel {
                    name: Set("ready-test".into()),
                    master_url: Set("https://master.invalid".into()),
                    access_key: Set("test-access".into()),
                    secret_key: Set("test-secret".into()),
                    storage_namespace: Set("test".into()),
                    is_enabled: Set(true),
                    resolved_transport: Set(ResolvedRemoteTransport::Direct),
                    desired_revision: Set(1),
                    applied_revision: Set(1),
                    created_at: Set(now),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .insert(state.writer_db())
                .await
                .unwrap();
                Some(binding.id)
            } else {
                None
            };
            if failure == "cache" {
                configure_cluster(&mut state);
                state.cache = Arc::new(FakeCache::new("redis", false));
            }
            if failure == "database" {
                state.db_handles =
                    aster_forge_db::DbHandles::single(sea_orm::DatabaseConnection::default());
            }
            let before = provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap();
            assert!(
                !before
                    .lines()
                    .any(|line| line.starts_with("aster_runtime_ready "))
            );
            let response = if follower {
                let follower_state = state.follower_view();
                if failure == "none" {
                    follower_state.binding_health.record_success(
                        follower_binding_id.expect("follower binding should exist"),
                    );
                }
                follower_ready(web::Data::new(follower_state)).await
            } else {
                super::primary_ready(web::Data::new(state), None).await
            };
            let ready = failure == "none";
            assert_eq!(
                response.status(),
                if ready {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                "follower={follower}, failure={failure}"
            );
            let raw = provider
                .export_prometheus(Duration::from_secs(1))
                .await
                .unwrap();
            let expected = format!("aster_runtime_ready {}", u8::from(ready));
            assert!(
                raw.lines().any(|line| line == expected),
                "follower={follower}, failure={failure}: {raw}"
            );
            provider.shutdown(Duration::from_secs(1)).await.unwrap();
        }
    }
}

#[actix_web::test]
async fn ready_checks_default_storage_readiness_without_write_probe() {
    let driver = ProbeDriver::healthy();
    let response = ready(web::Data::new(build_test_state(Some(driver.clone())).await)).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 1);
    assert_eq!(driver.put_calls.load(Ordering::SeqCst), 0);
    assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 0);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["data"]["status"], "ready");
}

#[actix_web::test]
async fn ready_returns_503_when_default_storage_readiness_fails() {
    let driver = ProbeDriver::failing();
    let response = ready(web::Data::new(build_test_state(Some(driver.clone())).await)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 1);
    assert_eq!(driver.put_calls.load(Ordering::SeqCst), 0);
    assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 0);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "storage.transient");
    assert_eq!(payload["msg"], READY_STORAGE_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn ready_allows_storage_setup_when_default_policy_is_missing() {
    let response = ready(web::Data::new(build_test_state(None).await)).await;

    assert_eq!(response.status(), StatusCode::OK);

    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["data"]["status"], "needs_storage");
}

#[actix_web::test]
async fn ready_allows_initial_admin_setup() {
    let state = build_test_state(None).await;
    let users =
        crate::db::repository::user_repo::find_all(state.writer_db(), state.account_store())
            .await
            .expect("health test administrator should load");
    for user in users {
        crate::db::repository::account_profile_repo::delete_by_id(state.writer_db(), user.id)
            .await
            .expect("health test administrator profile should delete");
    }

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["data"]["status"], "needs_admin");
}

#[actix_web::test]
async fn cluster_ready_allows_storage_setup_after_base_dependencies_pass() {
    let mut state = build_test_state(None).await;
    configure_cluster(&mut state);

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["data"]["status"], "needs_storage");
}

#[actix_web::test]
async fn cluster_ready_probes_deployment_managed_local_storage() {
    let driver = ProbeDriver::healthy();
    let mut state = build_test_state(Some(driver.clone())).await;
    configure_cluster(&mut state);

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 1);
}

#[actix_web::test]
async fn cluster_ready_rejects_unavailable_deployment_managed_local_storage() {
    let driver = ProbeDriver::failing();
    let mut state = build_test_state(Some(driver.clone())).await;
    configure_cluster(&mut state);

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 1);
    assert_eq!(driver.put_calls.load(Ordering::SeqCst), 0);
    assert_eq!(driver.delete_calls.load(Ordering::SeqCst), 0);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "storage.transient");
    assert_eq!(payload["msg"], READY_STORAGE_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn cluster_ready_rejects_memory_fallback_before_storage_probe() {
    let driver = ProbeDriver::healthy();
    let mut state = build_test_state(Some(driver.clone())).await;
    configure_cluster(&mut state);
    state.cache = Arc::new(FakeCache::new("memory", false));

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 0);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "config.error");
    assert_eq!(payload["msg"], super::READY_CACHE_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn single_ready_accepts_healthy_memory_fallback() {
    let driver = ProbeDriver::healthy();
    let mut state = build_test_state(Some(driver.clone())).await;
    let mut config = state.config.as_ref().clone();
    config.cache.backend = "redis".to_string();
    config.cache.endpoint = "redis://unavailable-cache.test:6379/0".into();
    state.config = Arc::new(config);
    state.cache = Arc::new(FakeCache::new("memory", true));

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 1);
}

#[actix_web::test]
async fn cluster_ready_rejects_failed_redis_health_check_before_storage_probe() {
    let driver = ProbeDriver::healthy();
    let mut state = build_test_state(Some(driver.clone())).await;
    configure_cluster(&mut state);
    state.cache = Arc::new(FakeCache::new("redis", false));

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 0);
}

#[actix_web::test]
async fn cluster_follower_ready_rejects_memory_fallback() {
    let mut state = build_test_state(None).await;
    configure_cluster(&mut state);
    state.cache = Arc::new(FakeCache::new("memory", false));

    let response = follower_ready(web::Data::new(state.follower_view())).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "config.error");
    assert_eq!(payload["msg"], super::READY_CACHE_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn cluster_ready_rejects_non_redis_configuration() {
    let mut state = build_test_state(None).await;
    let mut config = state.config.as_ref().clone();
    config.deployment.profile = crate::config::DeploymentProfile::Cluster;
    state.config = Arc::new(config);

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body::to_bytes(response.into_body())
        .await
        .expect("health response body should read");
    let payload: serde_json::Value =
        serde_json::from_slice(&body).expect("health response should be valid json");
    assert_eq!(payload["code"], "config.error");
    assert_eq!(payload["msg"], super::READY_CACHE_UNAVAILABLE_MESSAGE);
}

#[actix_web::test]
async fn readiness_checks_the_configured_cache_for_every_deployment_profile() {
    let driver = ProbeDriver::healthy();
    let mut state = build_test_state(Some(driver.clone())).await;
    state.cache = Arc::new(FakeCache::new("memory", false));

    let response = ready(web::Data::new(state)).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(driver.ready_calls.load(Ordering::SeqCst), 0);
}

#[cfg(feature = "metrics")]
const METRICS_USER: &str = "prometheus";
#[cfg(feature = "metrics")]
const METRICS_PASSWORD: &str = "metrics-test-password";

#[cfg(feature = "metrics")]
fn metrics_basic_auth(enabled: bool) -> aster_forge_metrics::MetricsBasicAuthConfig {
    use aster_forge_crypto::{
        PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
    };
    let policy = PasswordHashPolicy::new(
        PasswordHashWorkFactor::new(8, 1, 1, 32).unwrap(),
        PasswordHashVerificationLimits::default(),
    )
    .unwrap();
    aster_forge_metrics::MetricsBasicAuthConfig {
        enabled,
        username: METRICS_USER.into(),
        password_hash: hash_password(METRICS_PASSWORD, &policy).unwrap(),
    }
}

#[cfg(feature = "metrics")]
fn metrics_provider() -> aster_forge_metrics::MetricsProvider {
    aster_forge_metrics::MetricsProvider::builder()
        .with_prometheus()
        .unwrap()
        .build()
        .unwrap()
}

#[cfg(feature = "metrics")]
fn basic_authorization(user: &str, password: &str) -> String {
    use base64::{Engine as _, prelude::BASE64_STANDARD};
    format!(
        "Basic {}",
        BASE64_STANDARD.encode(format!("{user}:{password}"))
    )
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn metrics_route_answers_the_realm_challenge_with_no_store() {
    use actix_web::http::header;
    use aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth;

    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = true;
    let provider = metrics_provider();
    let auth = web::Data::new(MetricsBasicAuth::new(
        metrics_basic_auth(true),
        super::METRICS_REALM,
    ));
    let app = metrics_app!(provider, auth, config);

    for (authorization, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (
            Some(basic_authorization(METRICS_USER, "wrong")),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Some(basic_authorization(METRICS_USER, METRICS_PASSWORD)),
            StatusCode::OK,
        ),
    ] {
        let mut request = actix_web::test::TestRequest::get().uri("/health/metrics");
        if let Some(value) = &authorization {
            request = request.insert_header((header::AUTHORIZATION, value.as_str()));
        }
        let response = actix_web::test::call_service(&app, request.to_request()).await;
        assert_eq!(response.status(), expected, "{authorization:?}");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        if expected == StatusCode::UNAUTHORIZED {
            assert_eq!(
                response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
                "Basic realm=\"AsterDrive metrics\", charset=\"UTF-8\""
            );
            assert!(actix_web::test::read_body(response).await.is_empty());
        } else {
            assert_eq!(
                response.headers().get(header::CONTENT_TYPE).unwrap(),
                "text/plain; version=0.0.4; charset=utf-8"
            );
        }
    }
}

#[cfg(feature = "metrics")]
#[actix_web::test]
async fn disabled_metrics_auth_passes_through_and_keeps_no_store() {
    use aster_forge_middleware::metrics_auth::actix::MetricsBasicAuth;

    let mut config = ObservabilityConfig::default();
    config.prometheus.enabled = true;
    let provider = metrics_provider();
    let auth = web::Data::new(MetricsBasicAuth::new(
        metrics_basic_auth(false),
        super::METRICS_REALM,
    ));
    let app = metrics_app!(provider, auth, config);

    let response = actix_web::test::call_service(
        &app,
        actix_web::test::TestRequest::get()
            .uri("/health/metrics")
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(actix_web::http::header::CACHE_CONTROL)
            .unwrap(),
        "no-store"
    );
}

#[cfg(feature = "metrics")]
#[test]
fn saturated_metrics_auth_budget_answers_the_same_challenge() {
    use actix_web::http::{StatusCode, header};
    use aster_forge_middleware::metrics_auth::actix::{MetricsBasicAuth, ScrapeAccess};
    use futures::FutureExt as _;

    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    executor.block_on(async {
        let (entered, wait_entered) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            entered.send(()).unwrap();
            gate.recv().unwrap();
        });
        wait_entered.await.unwrap();

        let auth = web::Data::new(MetricsBasicAuth::new(
            metrics_basic_auth(true),
            super::METRICS_REALM,
        ));
        // A wrong username still starts password work, so both default permits are held once
        // these are in flight.
        let probe = basic_authorization("intruder", METRICS_PASSWORD);
        let wrong = actix_web::test::TestRequest::get()
            .insert_header((header::AUTHORIZATION, probe.as_str()))
            .to_http_request();
        for _ in 0..2 {
            assert!(auth.authorize(&wrong).now_or_never().is_none());
        }
        let valid = basic_authorization(METRICS_USER, METRICS_PASSWORD);
        let valid_request = actix_web::test::TestRequest::get()
            .insert_header((header::AUTHORIZATION, valid.as_str()))
            .to_http_request();
        let saturated = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            auth.authorize(&valid_request),
        )
        .await;
        assert_eq!(saturated, Ok(ScrapeAccess::Refused));

        let mut config = ObservabilityConfig::default();
        config.prometheus.enabled = true;
        let provider = metrics_provider();
        let app = metrics_app!(provider, auth.clone(), config);
        let response = actix_web::test::call_service(
            &app,
            actix_web::test::TestRequest::get()
                .uri("/health/metrics")
                .insert_header((header::AUTHORIZATION, valid.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Basic realm=\"AsterDrive metrics\", charset=\"UTF-8\""
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(actix_web::test::read_body(response).await.is_empty());

        release.send(()).unwrap();
        blocker.await.unwrap();
    });
}
