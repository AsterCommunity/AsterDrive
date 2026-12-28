//! Demand-driven capacity observation for upload admission.
//!
//! Capacity is an advisory snapshot, not a reservation. The coordinator keeps provider I/O out
//! of the common upload-init path by serving fresh observations, using stale-but-sufficient data
//! while one request refreshes it, and confirming stale rejection decisions before they reach a
//! client. Probe tasks are request-independent, bounded by timeout, coalesced per policy, and
//! limited globally.

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use std::sync::Arc;
use std::time::{Duration, Instant};

use aster_drive_metrics::SharedMetricsRecorder;
use aster_drive_model::entities::storage_policy;
use aster_drive_storage::{
    StorageCapacityAssessment, StorageCapacityInfo, StorageCapacityProbePolicy,
    StorageCapacityStatus, StorageDriver, StorageErrorKind,
};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use parking_lot::RwLock;
use tokio::sync::{Mutex, Notify, Semaphore};

use crate::errors::{AsterError, Result};

const MAX_CONCURRENT_CAPACITY_PROBES: usize = 8;
const CAPACITY_PROBE_WAIT_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapacityPolicyIdentity {
    connector_id: String,
    updated_at: chrono::DateTime<chrono::Utc>,
}

impl From<&storage_policy::Model> for CapacityPolicyIdentity {
    fn from(policy: &storage_policy::Model) -> Self {
        Self {
            connector_id: policy.connector_id.clone(),
            updated_at: policy.updated_at,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedCapacityObservation {
    result: Result<StorageCapacityInfo>,
    cached_at: Instant,
}

impl CachedCapacityObservation {
    fn age(&self) -> Duration {
        self.cached_at.elapsed()
    }

    fn fresh_for(&self, probe_policy: StorageCapacityProbePolicy) -> Duration {
        match &self.result {
            Ok(capacity) => match capacity.status {
                StorageCapacityStatus::Supported if capacity.available_bytes.is_some() => {
                    probe_policy.fresh_for
                }
                StorageCapacityStatus::Unsupported => probe_policy.stale_for,
                StorageCapacityStatus::Supported | StorageCapacityStatus::Unavailable => {
                    probe_policy.negative_for
                }
            },
            Err(_) => probe_policy.negative_for,
        }
    }

    fn assessment(&self, required_bytes: i64) -> Result<StorageCapacityAssessment> {
        self.result
            .clone()
            .map(|capacity| capacity.assess(required_bytes))
    }

    fn stale_sufficient_assessment(
        &self,
        required_bytes: i64,
        probe_policy: StorageCapacityProbePolicy,
    ) -> Option<StorageCapacityAssessment> {
        if self.age() > probe_policy.stale_for {
            return None;
        }
        match self.assessment(required_bytes) {
            Ok(assessment @ StorageCapacityAssessment::Sufficient { .. }) => Some(assessment),
            _ => None,
        }
    }

    fn usable_observation(&self) -> bool {
        matches!(
            &self.result,
            Ok(StorageCapacityInfo {
                status: StorageCapacityStatus::Supported,
                available_bytes: Some(_),
                ..
            } | StorageCapacityInfo {
                status: StorageCapacityStatus::Unsupported,
                ..
            })
        )
    }
}

#[derive(Debug, Clone, Default)]
struct CapacityProbeCache {
    latest: Option<CachedCapacityObservation>,
    last_usable: Option<CachedCapacityObservation>,
}

struct CapacityProbeState {
    identity: CapacityPolicyIdentity,
    cache: RwLock<CapacityProbeCache>,
    refresh_lock: Arc<Mutex<()>>,
    refresh_version: std::sync::atomic::AtomicU64,
    refresh_notify: Notify,
}

impl CapacityProbeState {
    fn new(identity: CapacityPolicyIdentity) -> Self {
        Self {
            identity,
            cache: RwLock::new(CapacityProbeCache::default()),
            refresh_lock: Arc::new(Mutex::new(())),
            refresh_version: std::sync::atomic::AtomicU64::new(0),
            refresh_notify: Notify::new(),
        }
    }

    fn cache(&self) -> CapacityProbeCache {
        self.cache.read().clone()
    }

    fn publish(&self, result: Result<StorageCapacityInfo>) {
        let observation = CachedCapacityObservation {
            result,
            cached_at: Instant::now(),
        };
        let mut cache = self.cache.write();
        if observation.usable_observation() {
            cache.last_usable = Some(observation.clone());
        }
        cache.latest = Some(observation);
        drop(cache);
        self.refresh_version
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.refresh_notify.notify_waiters();
    }

    fn version(&self) -> u64 {
        self.refresh_version
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

pub(crate) struct CapacityProbeCoordinator {
    states: DashMap<i64, Arc<CapacityProbeState>>,
    probe_limit: Arc<Semaphore>,
}

impl CapacityProbeCoordinator {
    pub(crate) fn new() -> Self {
        Self::with_max_concurrent_probes(MAX_CONCURRENT_CAPACITY_PROBES)
    }

    fn with_max_concurrent_probes(max_concurrent_probes: usize) -> Self {
        Self {
            states: DashMap::new(),
            probe_limit: Arc::new(Semaphore::new(max_concurrent_probes.max(1))),
        }
    }

    /// Independent minima over recently observed targets. Never sums disks or
    /// buckets that may be shared by several policies. No provider I/O.
    pub(crate) fn observed_minima(&self) -> [Option<u64>; 3] {
        let mut minima = [None; 3];
        for entry in &self.states {
            let cache = entry.cache();
            let Some(observation) = cache.latest else {
                continue;
            };
            if observation.age() > Duration::from_secs(60) {
                continue;
            }
            let Ok(capacity) = observation.result else {
                continue;
            };
            if capacity.status != StorageCapacityStatus::Supported {
                continue;
            }
            for (minimum, value) in minima.iter_mut().zip([
                capacity.available_bytes,
                capacity.total_bytes,
                capacity.used_bytes,
            ]) {
                if let Some(value) = value.and_then(|value| u64::try_from(value).ok()) {
                    *minimum = Some(minimum.map_or(value, |old: u64| old.min(value)));
                }
            }
        }
        minima
    }

    pub(crate) fn invalidate(&self, policy_id: i64) {
        self.states.remove(&policy_id);
    }

    pub(crate) fn invalidate_all(&self) {
        self.states.clear();
    }

    pub(crate) async fn assess(
        &self,
        policy: &storage_policy::Model,
        driver: Arc<dyn StorageDriver>,
        required_bytes: i64,
        metrics: SharedMetricsRecorder,
    ) -> Result<StorageCapacityAssessment> {
        if required_bytes < 0 {
            return Err(AsterError::validation_error(
                "capacity assessment required_bytes must be non-negative",
            ));
        }
        let probe_policy = driver
            .capacity_probe_policy()
            .validate()
            .map_err(AsterError::from)?;

        let state = self.state_for(policy);
        let cache = state.cache();
        if let Some(latest) = cache.latest.as_ref()
            && latest.age() <= latest.fresh_for(probe_policy)
        {
            if !latest.usable_observation()
                && let Some(stale) = cache.last_usable.as_ref().and_then(|usable| {
                    usable.stale_sufficient_assessment(required_bytes, probe_policy)
                })
            {
                metrics.record_storage_capacity_probe_cache("stale_after_error");
                return Ok(stale);
            }
            metrics.record_storage_capacity_probe_cache("fresh");
            return latest.assessment(required_bytes);
        }
        if let Some(assessment) = cache
            .last_usable
            .as_ref()
            .and_then(|usable| usable.stale_sufficient_assessment(required_bytes, probe_policy))
        {
            metrics.record_storage_capacity_probe_cache("stale_sufficient");
            self.trigger_refresh(
                policy.id,
                policy.connector_id.clone(),
                state,
                driver,
                metrics,
                probe_policy,
            );
            return Ok(assessment);
        }
        if cache.latest.is_some() {
            metrics.record_storage_capacity_probe_cache("confirm_refresh");
        } else {
            metrics.record_storage_capacity_probe_cache("cold");
        }

        self.refresh_and_wait(policy, state, driver, required_bytes, metrics, probe_policy)
            .await
    }

    fn state_for(&self, policy: &storage_policy::Model) -> Arc<CapacityProbeState> {
        let identity = CapacityPolicyIdentity::from(policy);
        match self.states.entry(policy.id) {
            Entry::Occupied(mut entry) => {
                if entry.get().identity == identity {
                    entry.get().clone()
                } else {
                    let state = Arc::new(CapacityProbeState::new(identity));
                    entry.insert(state.clone());
                    state
                }
            }
            Entry::Vacant(entry) => {
                let state = Arc::new(CapacityProbeState::new(identity));
                entry.insert(state.clone());
                state
            }
        }
    }

    async fn refresh_and_wait(
        &self,
        policy: &storage_policy::Model,
        state: Arc<CapacityProbeState>,
        driver: Arc<dyn StorageDriver>,
        required_bytes: i64,
        metrics: SharedMetricsRecorder,
        probe_policy: StorageCapacityProbePolicy,
    ) -> Result<StorageCapacityAssessment> {
        let baseline_version = state.version();
        let notified = state.refresh_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        self.trigger_refresh(
            policy.id,
            policy.connector_id.clone(),
            state.clone(),
            driver,
            metrics,
            probe_policy,
        );

        let wait_timeout = probe_policy
            .probe_timeout
            .checked_add(CAPACITY_PROBE_WAIT_GRACE)
            .unwrap_or(probe_policy.probe_timeout);
        if state.version() == baseline_version
            && tokio::time::timeout(wait_timeout, &mut notified)
                .await
                .is_err()
        {
            return Err(capacity_probe_timeout_error(
                "wait for coalesced storage capacity probe",
            ));
        }
        state
            .cache()
            .latest
            .ok_or_else(|| {
                AsterError::internal_error(
                    "capacity probe completed without publishing an observation",
                )
            })?
            .assessment(required_bytes)
    }

    fn trigger_refresh(
        &self,
        policy_id: i64,
        connector_id: String,
        state: Arc<CapacityProbeState>,
        driver: Arc<dyn StorageDriver>,
        metrics: SharedMetricsRecorder,
        probe_policy: StorageCapacityProbePolicy,
    ) {
        let Ok(refresh_guard) = state.refresh_lock.clone().try_lock_owned() else {
            return;
        };
        let probe_limit = self.probe_limit.clone();
        let probe_timeout = probe_policy.probe_timeout;
        let observed_at = match aster_drive_migration::system_clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        {
            Ok(now) => now,
            Err(error) => {
                tracing::warn!(%error, "failed to read clock for storage capacity probe");
                chrono::DateTime::<chrono::Utc>::UNIX_EPOCH
            }
        };
        tokio::spawn(async move {
            let _refresh_guard = refresh_guard;
            let started_at = Instant::now();
            let probe = async {
                let _permit = probe_limit.acquire_owned().await.map_err(|_| {
                    AsterError::internal_error("storage capacity probe limiter is closed")
                })?;
                match driver.capacity_info().await {
                    Ok(capacity) => Ok(capacity),
                    Err(error) if error.kind() == StorageErrorKind::Unsupported => {
                        Ok(StorageCapacityInfo::unsupported(
                            format!("{connector_id}_driver"),
                            observed_at,
                        ))
                    }
                    Err(error) => Err(AsterError::from(error)),
                }
            };
            let (result, outcome) = match tokio::time::timeout(probe_timeout, probe).await {
                Ok(Ok(capacity)) => {
                    let outcome = capacity_status_metric_label(capacity.status);
                    (Ok(capacity), outcome)
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        policy_id,
                        error_kind = error
                            .storage_error_kind()
                            .map(StorageErrorKind::as_str)
                            .unwrap_or("unknown"),
                        "storage capacity probe failed"
                    );
                    (Err(error), "failure")
                }
                Err(_) => {
                    tracing::warn!(policy_id, "storage capacity probe timed out");
                    (
                        Err(capacity_probe_timeout_error("probe storage capacity")),
                        "timeout",
                    )
                }
            };
            metrics.record_storage_capacity_probe(outcome, started_at.elapsed().as_secs_f64());
            state.publish(result);
        });
    }
}

fn capacity_status_metric_label(status: StorageCapacityStatus) -> &'static str {
    match status {
        StorageCapacityStatus::Supported => "supported",
        StorageCapacityStatus::Unsupported => "unsupported",
        StorageCapacityStatus::Unavailable => "unavailable",
    }
}

fn capacity_probe_timeout_error(context: &str) -> AsterError {
    AsterError::from(aster_drive_storage::storage_driver_error(
        StorageErrorKind::Transient,
        format!("{context} timed out"),
    ))
}

#[cfg(test)]
mod tests;
