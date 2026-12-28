use crate::test_support::test_now;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio::io::AsyncRead;

use super::*;
use aster_drive_storage::{BlobMetadata, StorageError, storage_driver_error};

#[derive(Default)]
struct ProbeConcurrency {
    active: AtomicUsize,
    max_active: AtomicUsize,
}

struct ActiveProbeGuard<'a> {
    concurrency: &'a ProbeConcurrency,
}

impl Drop for ActiveProbeGuard<'_> {
    fn drop(&mut self) {
        self.concurrency.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ProbeDriver {
    calls: AtomicUsize,
    responses: std::sync::Mutex<VecDeque<aster_drive_storage::Result<StorageCapacityInfo>>>,
    fallback: aster_drive_storage::Result<StorageCapacityInfo>,
    delay: Duration,
    concurrency: Arc<ProbeConcurrency>,
    probe_policy: StorageCapacityProbePolicy,
}

impl ProbeDriver {
    fn new(
        responses: Vec<aster_drive_storage::Result<StorageCapacityInfo>>,
        fallback: aster_drive_storage::Result<StorageCapacityInfo>,
        delay: Duration,
    ) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            responses: std::sync::Mutex::new(responses.into()),
            fallback,
            delay,
            concurrency: Arc::new(ProbeConcurrency::default()),
            probe_policy: StorageCapacityProbePolicy {
                fresh_for: Duration::from_millis(10),
                stale_for: Duration::from_millis(500),
                negative_for: Duration::from_millis(10),
                probe_timeout: Duration::from_millis(100),
            },
        }
    }

    fn with_concurrency(mut self, concurrency: Arc<ProbeConcurrency>) -> Self {
        self.concurrency = concurrency;
        self
    }

    fn with_probe_timeout(mut self, probe_timeout: Duration) -> Self {
        self.probe_policy.probe_timeout = probe_timeout;
        self
    }
}

#[async_trait]
impl StorageDriver for ProbeDriver {
    async fn put(&self, path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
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

    async fn capacity_info(&self) -> aster_drive_storage::Result<StorageCapacityInfo> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.concurrency.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.concurrency
            .max_active
            .fetch_max(active, Ordering::SeqCst);
        let _guard = ActiveProbeGuard {
            concurrency: &self.concurrency,
        };
        tokio::time::sleep(self.delay).await;
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone())
    }

    fn capacity_probe_policy(&self) -> StorageCapacityProbePolicy {
        self.probe_policy
    }
}

fn capacity(status: StorageCapacityStatus, available_bytes: Option<i64>) -> StorageCapacityInfo {
    StorageCapacityInfo {
        status,
        total_bytes: available_bytes,
        available_bytes,
        used_bytes: None,
        source: "test".to_string(),
        observed_at: test_now(),
    }
}

fn policy(id: i64) -> storage_policy::Model {
    let now = test_now();
    storage_policy::Model {
        id,
        name: format!("Policy {id}"),
        connector_id: "asterdrive.storage.local".to_string(),
        storage_config: aster_drive_model::types::StoredStoragePolicyConfig::from(
            r#"{"format_version":1,"connector":{"format_version":1,"connector_id":"asterdrive.storage.local","schema_version":1,"values":{"base_path":"/tmp","content_dedup":false}},"behavior":{"format_version":1,"schema_version":1,"values":{}}}"#.to_string(),
        ),
        max_file_size: 0,
        allowed_types: aster_drive_model::types::StoredStoragePolicyAllowedTypes::from(
            "[]".to_string(),
        ),
        is_default: false,
        chunk_size: 1024,
        created_at: now,
        updated_at: now,
    }
}

fn coordinator(max_concurrent: usize) -> CapacityProbeCoordinator {
    CapacityProbeCoordinator::with_max_concurrent_probes(max_concurrent)
}

fn sufficient(bytes: i64) -> aster_drive_storage::Result<StorageCapacityInfo> {
    Ok(capacity(StorageCapacityStatus::Supported, Some(bytes)))
}

fn transient_error() -> aster_drive_storage::Result<StorageCapacityInfo> {
    Err(storage_driver_error(
        StorageErrorKind::Transient,
        "injected capacity failure",
    ))
}

fn force_cached_age(coordinator: &CapacityProbeCoordinator, policy_id: i64, age: Duration) {
    let state = coordinator.states.get(&policy_id).unwrap().clone();
    let mut cache = state.cache.write();
    if let Some(latest) = cache.latest.as_mut() {
        latest.cached_at = Instant::now() - age;
    }
    if let Some(usable) = cache.last_usable.as_mut() {
        usable.cached_at = Instant::now() - age;
    }
}

async fn wait_for_calls(driver: &ProbeDriver, expected: usize) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while driver.calls.load(Ordering::SeqCst) < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("capacity probe should start");
}

async fn wait_for_version(coordinator: &CapacityProbeCoordinator, policy_id: i64, expected: u64) {
    let state = coordinator.states.get(&policy_id).unwrap().clone();
    tokio::time::timeout(Duration::from_secs(1), async {
        while state.version() < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("capacity probe result should be published");
}

#[tokio::test]
async fn cold_probe_is_singleflight_and_survives_first_waiter_cancellation() {
    let coordinator = Arc::new(coordinator(8));
    let policy = policy(1);
    let driver = Arc::new(ProbeDriver::new(
        vec![],
        sufficient(100),
        Duration::from_millis(40),
    ));
    let first_coordinator = coordinator.clone();
    let first_driver = driver.clone();
    let first_policy = policy.clone();
    let first = tokio::spawn(async move {
        first_coordinator
            .assess(
                &first_policy,
                first_driver,
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
    });
    wait_for_calls(&driver, 1).await;
    first.abort();

    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let coordinator = coordinator.clone();
        let driver = driver.clone();
        let policy = policy.clone();
        tasks.spawn(async move {
            coordinator
                .assess(&policy, driver, 10, aster_drive_metrics::NoopMetrics::arc())
                .await
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert!(matches!(
            result.unwrap().unwrap(),
            StorageCapacityAssessment::Sufficient { .. }
        ));
    }
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fresh_observation_is_reused_and_explicit_invalidation_reprobes() {
    let coordinator = coordinator(8);
    let policy = policy(2);
    let driver = Arc::new(ProbeDriver::new(vec![], sufficient(100), Duration::ZERO));

    for _ in 0..2 {
        assert!(matches!(
            coordinator
                .assess(
                    &policy,
                    driver.clone(),
                    10,
                    aster_drive_metrics::NoopMetrics::arc(),
                )
                .await
                .unwrap(),
            StorageCapacityAssessment::Sufficient { .. }
        ));
    }
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);

    coordinator.invalidate(policy.id);
    coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stale_sufficient_is_served_while_single_refresh_updates_snapshot() {
    let coordinator = coordinator(8);
    let policy = policy(3);
    let driver = Arc::new(ProbeDriver::new(
        vec![sufficient(100), sufficient(5)],
        sufficient(5),
        Duration::from_millis(80),
    ));
    coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    force_cached_age(&coordinator, policy.id, Duration::from_millis(20));

    let stale = tokio::time::timeout(
        Duration::from_millis(50),
        coordinator.assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        ),
    )
    .await
    .expect("stale sufficient observation should not wait for provider I/O")
    .unwrap();
    assert!(matches!(
        stale,
        StorageCapacityAssessment::Sufficient { .. }
    ));
    wait_for_calls(&driver, 2).await;
    wait_for_version(&coordinator, policy.id, 2).await;
    force_cached_age(&coordinator, policy.id, Duration::ZERO);
    assert!(matches!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap(),
        StorageCapacityAssessment::Insufficient { .. }
    ));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_stale_refresh_keeps_sufficient_snapshot_without_masking_large_request() {
    let coordinator = coordinator(8);
    let policy = policy(21);
    let driver = Arc::new(ProbeDriver::new(
        vec![sufficient(100), transient_error()],
        transient_error(),
        Duration::from_millis(20),
    ));
    coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    force_cached_age(&coordinator, policy.id, Duration::from_millis(20));

    assert!(matches!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap(),
        StorageCapacityAssessment::Sufficient { .. }
    ));
    wait_for_calls(&driver, 2).await;
    wait_for_version(&coordinator, policy.id, 2).await;
    force_cached_age(&coordinator, policy.id, Duration::ZERO);

    assert!(matches!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap(),
        StorageCapacityAssessment::Sufficient { .. }
    ));
    assert!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                101,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .is_err(),
        "a recent refresh error must replace a stale insufficient conclusion"
    );
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn stale_insufficient_is_confirmed_before_rejection() {
    let coordinator = coordinator(8);
    let policy = policy(4);
    let driver = Arc::new(ProbeDriver::new(
        vec![sufficient(5), sufficient(100)],
        sufficient(100),
        Duration::ZERO,
    ));
    let first = coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    assert!(matches!(
        first,
        StorageCapacityAssessment::Insufficient { .. }
    ));
    force_cached_age(&coordinator, policy.id, Duration::from_millis(20));

    let confirmed = coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    assert!(matches!(
        confirmed,
        StorageCapacityAssessment::Sufficient { .. }
    ));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn transient_failure_is_negative_cached_then_retried() {
    let coordinator = coordinator(8);
    let policy = policy(5);
    let driver = Arc::new(ProbeDriver::new(
        vec![transient_error(), sufficient(100)],
        sufficient(100),
        Duration::ZERO,
    ));
    assert!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .is_err()
    );
    assert!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .is_err()
    );
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);

    force_cached_age(&coordinator, policy.id, Duration::from_millis(20));
    assert!(matches!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap(),
        StorageCapacityAssessment::Sufficient { .. }
    ));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn runtime_unsupported_is_cached_as_capability_result() {
    let coordinator = coordinator(8);
    let policy = policy(6);
    let driver = Arc::new(ProbeDriver::new(
        vec![],
        Err(StorageError::new(
            StorageErrorKind::Unsupported,
            "capacity unsupported",
        )),
        Duration::ZERO,
    ));
    for _ in 0..2 {
        assert_eq!(
            coordinator
                .assess(
                    &policy,
                    driver.clone(),
                    10,
                    aster_drive_metrics::NoopMetrics::arc(),
                )
                .await
                .unwrap(),
            StorageCapacityAssessment::Unsupported
        );
    }
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn probe_timeout_is_bounded_and_retryable() {
    let coordinator = CapacityProbeCoordinator::with_max_concurrent_probes(1);
    let policy = policy(7);
    let driver = Arc::new(
        ProbeDriver::new(vec![], sufficient(100), Duration::from_millis(100))
            .with_probe_timeout(Duration::from_millis(20)),
    );

    let started_at = Instant::now();
    let error = coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap_err();
    assert!(started_at.elapsed() < Duration::from_millis(80));
    assert_eq!(
        error.storage_error_kind(),
        Some(StorageErrorKind::Transient)
    );
    assert_eq!(driver.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn global_probe_limit_bounds_different_policies() {
    let coordinator = Arc::new(coordinator(2));
    let concurrency = Arc::new(ProbeConcurrency::default());
    let mut tasks = tokio::task::JoinSet::new();
    for id in 10..16 {
        let coordinator = coordinator.clone();
        let policy = policy(id);
        let driver = Arc::new(
            ProbeDriver::new(vec![], sufficient(100), Duration::from_millis(20))
                .with_concurrency(concurrency.clone()),
        );
        tasks.spawn(async move {
            coordinator
                .assess(&policy, driver, 10, aster_drive_metrics::NoopMetrics::arc())
                .await
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert!(matches!(
            result.unwrap().unwrap(),
            StorageCapacityAssessment::Sufficient { .. }
        ));
    }
    assert_eq!(concurrency.max_active.load(Ordering::SeqCst), 2);
    assert_eq!(concurrency.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn policy_revision_change_does_not_reuse_old_observation() {
    let coordinator = coordinator(8);
    let mut policy = policy(20);
    let driver = Arc::new(ProbeDriver::new(
        vec![sufficient(100), sufficient(5)],
        sufficient(5),
        Duration::ZERO,
    ));
    coordinator
        .assess(
            &policy,
            driver.clone(),
            10,
            aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
    policy.updated_at += chrono::Duration::seconds(1);

    assert!(matches!(
        coordinator
            .assess(
                &policy,
                driver.clone(),
                10,
                aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap(),
        StorageCapacityAssessment::Insufficient { .. }
    ));
    assert_eq!(driver.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn metric_projection_ignores_unsupported_failed_and_expired_observations() {
    let coordinator = coordinator(4);
    let first = coordinator.state_for(&policy(1));
    first.publish(Ok(StorageCapacityInfo {
        status: StorageCapacityStatus::Supported,
        available_bytes: Some(30),
        total_bytes: Some(100),
        used_bytes: Some(70),
        source: "test".into(),
        observed_at: test_now(),
    }));
    let second = coordinator.state_for(&policy(2));
    second.publish(Ok(StorageCapacityInfo {
        status: StorageCapacityStatus::Supported,
        available_bytes: Some(20),
        total_bytes: Some(200),
        used_bytes: None,
        source: "test".into(),
        observed_at: test_now(),
    }));
    assert_eq!(
        coordinator.observed_minima(),
        [Some(20), Some(100), Some(70)]
    );
    second.publish(Ok(StorageCapacityInfo::unsupported("test", test_now())));
    assert_eq!(
        coordinator.observed_minima(),
        [Some(30), Some(100), Some(70)]
    );
    first.cache.write().latest.as_mut().unwrap().cached_at =
        Instant::now() - Duration::from_secs(61);
    assert_eq!(coordinator.observed_minima(), [None, None, None]);
    first.publish(Err(AsterError::internal_error("probe failed")));
    assert_eq!(coordinator.observed_minima(), [None, None, None]);
}
