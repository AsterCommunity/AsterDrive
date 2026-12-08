use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_runtime::{
    RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseDbStore, RuntimeLeaseFence,
    RuntimeLeaseFenceError, RuntimeLeaseStore,
};
use aster_forge_utils::id::RuntimeId;
use chrono::{DateTime, Utc};

use crate::config::DeploymentConfig;
use crate::db::repository::remote_tunnel_owner_repo;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::remote_tunnel_owner;
use aster_drive_storage::StorageErrorKind;

/// Reverse tunnel owner lease TTL; a lease not renewed within this window
/// lapses and another primary may take over.
pub const REMOTE_TUNNEL_OWNER_LEASE_TTL: Duration = Duration::from_secs(45);
/// Interval between owner lease renewals; renewals must run well inside
/// `REMOTE_TUNNEL_OWNER_LEASE_TTL`.
pub const REMOTE_TUNNEL_OWNER_RENEW_INTERVAL: Duration = Duration::from_secs(15);
type RemoteTunnelStreamClaimCounter = Arc<tokio::sync::Mutex<usize>>;

/// Snapshot of the primary runtime currently owning one follower's reverse tunnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTunnelOwnerLease {
    /// Follower the lease covers.
    pub remote_node_id: i64,
    /// Identifier of the owning runtime.
    pub runtime_id: String,
    /// Internal endpoint standbys proxy tunnel traffic through.
    pub internal_endpoint: String,
    /// Token fencing lease operations against stale owners.
    pub fencing_token: String,
    /// Lease expiry (UTC); past this point the lease no longer confers ownership.
    pub lease_expires_at: DateTime<Utc>,
}

impl From<remote_tunnel_owner::Model> for RemoteTunnelOwnerLease {
    fn from(value: remote_tunnel_owner::Model) -> Self {
        Self {
            remote_node_id: value.remote_node_id,
            runtime_id: value.runtime_id,
            internal_endpoint: value.internal_endpoint,
            fencing_token: value.fencing_token,
            lease_expires_at: value.lease_expires_at,
        }
    }
}

/// Outcome of trying to claim a follower's reverse tunnel ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTunnelOwnerClaim {
    /// This runtime holds the lease.
    Owned(RemoteTunnelOwnerLease),
    /// Another runtime owns the tunnel; the current lease is carried when
    /// observable.
    Standby(Option<RemoteTunnelOwnerLease>),
}

pub(super) struct RemoteTunnelOwnerReleaseGuard {
    directory: Option<Arc<RemoteTunnelOwnerDirectory>>,
    remote_node_id: i64,
}

impl RemoteTunnelOwnerReleaseGuard {
    fn new(directory: Arc<RemoteTunnelOwnerDirectory>, remote_node_id: i64) -> Self {
        Self {
            directory: Some(directory),
            remote_node_id,
        }
    }

    pub(super) fn unmanaged(remote_node_id: i64) -> Self {
        Self {
            directory: None,
            remote_node_id,
        }
    }

    pub(super) fn directory(&self) -> Option<Arc<RemoteTunnelOwnerDirectory>> {
        self.directory.clone()
    }

    pub(super) async fn run_and_release<T>(
        mut self,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let result = operation.await;
        if let Some(directory) = self.directory.as_ref().cloned()
            && release_stream_owner_with_warning(&directory, self.remote_node_id).await
        {
            self.directory = None;
        }
        result
    }
}

impl Drop for RemoteTunnelOwnerReleaseGuard {
    fn drop(&mut self) {
        let Some(directory) = self.directory.take() else {
            return;
        };
        let remote_node_id = self.remote_node_id;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                remote_node_id,
                runtime_id = %directory.runtime_id(),
                "could not schedule reverse tunnel owner lease release without an active Tokio runtime"
            );
            return;
        };
        let _release_task = runtime.spawn(async move {
            release_stream_owner_with_warning(&directory, remote_node_id).await;
        });
    }
}

pub(super) enum RemoteTunnelStreamOwnerClaim {
    Owned(RemoteTunnelOwnerReleaseGuard),
    Standby(Option<RemoteTunnelOwnerLease>),
}

async fn release_stream_owner_with_warning(
    directory: &RemoteTunnelOwnerDirectory,
    remote_node_id: i64,
) -> bool {
    match directory.release_stream_claim(remote_node_id).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                remote_node_id,
                runtime_id = %directory.runtime_id(),
                "failed to release reverse tunnel owner lease: {error}"
            );
            false
        }
    }
}

/// Cluster-wide directory that owns follower tunnel leases in the shared
/// database: claims, renews, releases, and publishes owner identity so
/// standbys can proxy through the owner's internal endpoint.
#[derive(Clone)]
pub struct RemoteTunnelOwnerDirectory {
    db: sea_orm::DatabaseConnection,
    leases: RuntimeLeaseDbStore,
    /// Dates the directory rows.
    clock: Clock,
    /// This process's runtime id: the owner of its tunnel leases.
    instance: RuntimeId,
    runtime_id: String,
    internal_endpoint: String,
    fencing_token: String,
    proxy_secret: String,
    /// The fence of each tunnel lease this directory acquired, by follower id.
    fences: Arc<parking_lot::Mutex<HashMap<i64, RuntimeLeaseFence>>>,
    stream_claims: Arc<tokio::sync::Mutex<HashMap<i64, RemoteTunnelStreamClaimCounter>>>,
}

impl RemoteTunnelOwnerDirectory {
    /// Builds the directory for this runtime; `None` when the internal proxy
    /// is disabled (single-node deployments run without lease management).
    /// `instance` is the process's runtime id, which owns the tunnel leases and
    /// fences the persisted owner rows; `clock` dates the rows (the process's Forge clock).
    /// Errors on an unusable `internal_endpoint`.
    pub fn from_deployment(
        db: sea_orm::DatabaseConnection,
        leases: RuntimeLeaseDbStore,
        clock: Clock,
        deployment: &DeploymentConfig,
        instance: RuntimeId,
    ) -> Result<Option<Self>> {
        if !deployment.internal_proxy_enabled() {
            return Ok(None);
        }

        let mut endpoint =
            url::Url::parse(deployment.internal_endpoint.trim()).map_err(|error| {
                AsterError::config_error(format!(
                    "parse deployment.internal_endpoint for tunnel proxy: {error}"
                ))
            })?;
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        let normalized_endpoint = endpoint.as_str().trim_end_matches('/').to_string();
        // The lease owner id is the runtime id, so the persisted owner row's fencing token is the
        // same value: `current_owner` matches the row against the lease holder.
        let runtime_id = instance.to_string();

        Ok(Some(Self {
            db,
            leases,
            clock,
            instance,
            fencing_token: runtime_id.clone(),
            runtime_id,
            internal_endpoint: normalized_endpoint,
            proxy_secret: deployment.internal_proxy_secret.clone(),
            fences: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            stream_claims: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }))
    }

    /// Identifier of this runtime.
    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    /// Internal endpoint other primaries proxy tunnel traffic through.
    pub fn internal_endpoint(&self) -> &str {
        &self.internal_endpoint
    }

    /// Fencing token minted for this runtime instance.
    pub fn fencing_token(&self) -> &str {
        &self.fencing_token
    }

    /// Shared secret signing proxy requests between primaries.
    pub fn proxy_secret(&self) -> &str {
        &self.proxy_secret
    }

    /// Whether `owner` was issued by this exact directory instance (matching
    /// runtime id and fencing token).
    pub fn is_local_owner(&self, owner: &RemoteTunnelOwnerLease) -> bool {
        owner.runtime_id == self.runtime_id && owner.fencing_token == self.fencing_token
    }

    /// Tries to acquire the tunnel owner lease for one follower in the shared
    /// database, returning the standby view of the current owner when someone
    /// else holds it.
    pub async fn try_claim(&self, remote_node_id: i64) -> Result<RemoteTunnelOwnerClaim> {
        let lease_id = owner_lease_id(remote_node_id)?;
        let claim = RuntimeLeaseClaim {
            lease_id: &lease_id,
            owner_id: &self.instance,
            ttl: REMOTE_TUNNEL_OWNER_LEASE_TTL,
        };

        match self.leases.try_acquire(claim).await.map_err(lease_error)? {
            RuntimeLeaseAcquire::Acquired { generation } => {
                let fence = RuntimeLeaseFence {
                    lease_id,
                    owner_id: self.instance.clone(),
                    generation,
                };
                self.fences.lock().insert(remote_node_id, fence.clone());
                if let Some(owner) = self.persist_owner(remote_node_id, &fence).await? {
                    return Ok(RemoteTunnelOwnerClaim::Owned(owner));
                }
                // Taken over between the acquisition and the directory write.
                self.forget_fence(remote_node_id, &fence);
                Ok(RemoteTunnelOwnerClaim::Standby(
                    self.current_owner(remote_node_id).await?,
                ))
            }
            RuntimeLeaseAcquire::Standby { .. } => Ok(RemoteTunnelOwnerClaim::Standby(
                self.current_owner(remote_node_id).await?,
            )),
        }
    }

    pub(super) async fn try_claim_stream(
        self: &Arc<Self>,
        remote_node_id: i64,
    ) -> Result<RemoteTunnelStreamOwnerClaim> {
        let claim_counter = self.stream_claim_counter(remote_node_id).await;
        let mut claim_count = claim_counter.lock().await;
        match self.try_claim(remote_node_id).await? {
            RemoteTunnelOwnerClaim::Owned(_) => {
                *claim_count += 1;
                Ok(RemoteTunnelStreamOwnerClaim::Owned(
                    RemoteTunnelOwnerReleaseGuard::new(self.clone(), remote_node_id),
                ))
            }
            RemoteTunnelOwnerClaim::Standby(owner) => {
                Ok(RemoteTunnelStreamOwnerClaim::Standby(owner))
            }
        }
    }

    async fn stream_claim_counter(&self, remote_node_id: i64) -> RemoteTunnelStreamClaimCounter {
        let mut stream_claims = self.stream_claims.lock().await;
        stream_claims
            .entry(remote_node_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(0)))
            .clone()
    }

    /// Renews this runtime's owner lease for one follower. Returns `false`
    /// when the lease was lost or fenced by another runtime.
    pub async fn renew(&self, remote_node_id: i64) -> Result<bool> {
        let Some(fence) = self.fences.lock().get(&remote_node_id).cloned() else {
            return Ok(false);
        };
        let renewed = self
            .leases
            .renew(&fence, REMOTE_TUNNEL_OWNER_LEASE_TTL)
            .await
            .map_err(lease_error)?;
        if !renewed || self.persist_owner(remote_node_id, &fence).await?.is_none() {
            self.forget_fence(remote_node_id, &fence);
            return Ok(false);
        }
        Ok(true)
    }

    /// Drops the stored fence of `remote_node_id` when it is still `fence`.
    fn forget_fence(&self, remote_node_id: i64, fence: &RuntimeLeaseFence) {
        let mut fences = self.fences.lock();
        if fences.get(&remote_node_id) == Some(fence) {
            fences.remove(&remote_node_id);
        }
    }

    /// Releases the owner lease for one follower, allowing immediate takeover
    /// by another runtime. Fenced by the issuing fencing token.
    pub async fn release(&self, remote_node_id: i64) -> Result<()> {
        // The fence stays stored until the lease release returns: a release cancelled on the way
        // (the guard's drop retry runs `release` again) must still find it to release the lease.
        let fence = self.fences.lock().get(&remote_node_id).cloned();
        if let Some(fence) = fence {
            self.leases.release(&fence).await.map_err(lease_error)?;
            self.forget_fence(remote_node_id, &fence);
        }
        remote_tunnel_owner_repo::delete_if_fencing_token(
            &self.db,
            remote_node_id,
            &self.fencing_token,
        )
        .await?;
        Ok(())
    }

    async fn release_stream_claim(&self, remote_node_id: i64) -> Result<()> {
        let claim_counter = {
            let stream_claims = self.stream_claims.lock().await;
            stream_claims.get(&remote_node_id).cloned()
        };
        let Some(claim_counter) = claim_counter else {
            tracing::warn!(
                remote_node_id,
                runtime_id = %self.runtime_id(),
                "reverse tunnel stream owner claim was already released"
            );
            return Ok(());
        };
        let mut claim_count = claim_counter.lock().await;
        if *claim_count == 0 {
            tracing::warn!(
                remote_node_id,
                runtime_id = %self.runtime_id(),
                "reverse tunnel stream owner claim was already released"
            );
            return Ok(());
        }
        if *claim_count > 1 {
            *claim_count -= 1;
            return Ok(());
        }
        self.release(remote_node_id).await?;
        *claim_count = 0;
        drop(claim_count);

        let mut stream_claims = self.stream_claims.lock().await;
        let Some(current_counter) = stream_claims.get(&remote_node_id) else {
            return Ok(());
        };
        if !Arc::ptr_eq(current_counter, &claim_counter) {
            return Ok(());
        }
        if *claim_counter.lock().await == 0 {
            stream_claims.remove(&remote_node_id);
        }
        Ok(())
    }

    /// Reads the currently observable owner lease for one follower; `None`
    /// when the lease store reports no holder (never acquired, released, or
    /// expired by the store's clock, `expires_at <= now`) or the persisted
    /// directory row does not belong to the holder. The returned expiry is the
    /// lease's, not the row's.
    pub async fn current_owner(
        &self,
        remote_node_id: i64,
    ) -> Result<Option<RemoteTunnelOwnerLease>> {
        let Some(holder) = self
            .leases
            .current_holder(&owner_lease_id(remote_node_id)?)
            .await
            .map_err(lease_error)?
        else {
            return Ok(None);
        };
        let owner = remote_tunnel_owner_repo::find_by_remote_node_id(&self.db, remote_node_id)
            .await?
            .filter(|owner| {
                owner.fencing_token == holder.owner_id && !owner.internal_endpoint.trim().is_empty()
            });
        Ok(owner.map(|owner| RemoteTunnelOwnerLease {
            lease_expires_at: holder.expires_at,
            ..RemoteTunnelOwnerLease::from(owner)
        }))
    }

    /// Reports whether this runtime still holds the follower's tunnel lease
    /// under `fencing_token`; proxy handlers call this before relaying traffic.
    pub async fn verify_local_fencing(
        &self,
        remote_node_id: i64,
        fencing_token: &str,
    ) -> Result<bool> {
        Ok(self
            .current_owner(remote_node_id)
            .await?
            .is_some_and(|owner| {
                self.is_local_owner(&owner) && owner.fencing_token == fencing_token
            }))
    }

    /// Runs `operation` while holding and periodically renewing the follower's
    /// tunnel lease; errors with a transient "fenced" failure before the
    /// operation starts or mid-flight if the lease is lost.
    pub async fn run_while_owned<T>(
        &self,
        remote_node_id: i64,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if !self.renew(remote_node_id).await? {
            return Err(owner_fenced_error(remote_node_id));
        }

        let mut renewal = tokio::time::interval(REMOTE_TUNNEL_OWNER_RENEW_INTERVAL);
        renewal.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        renewal.tick().await;
        tokio::pin!(operation);

        loop {
            tokio::select! {
                result = &mut operation => return result,
                _ = renewal.tick() => {
                    if !self.renew(remote_node_id).await? {
                        return Err(owner_fenced_error(remote_node_id));
                    }
                }
            }
        }
    }

    /// Writes this runtime's directory row for `remote_node_id` in one transaction that first
    /// checks `fence` (the acquisition the caller just took or renewed). A takeover between that
    /// lease step and this write supersedes the fence, so the write is skipped and `None`
    /// returned: a former owner can never overwrite the new owner's row. The check holds the
    /// lease row until the transaction ends, so a takeover waits for the write instead.
    ///
    /// The row's `lease_expires_at` is informational; [`Self::current_owner`] reports the
    /// lease's own expiry.
    async fn persist_owner(
        &self,
        remote_node_id: i64,
        fence: &RuntimeLeaseFence,
    ) -> Result<Option<RemoteTunnelOwnerLease>> {
        aster_forge_db::pause_point!("remote_tunnel_owner.before_directory_write");
        let leases = &self.leases;
        aster_forge_db::transaction::with_transaction(&self.db, async |txn| {
            match leases.check_fence_in(txn, fence).await {
                Ok(()) => {}
                Err(RuntimeLeaseFenceError::Superseded { .. }) => return Ok(None),
                Err(RuntimeLeaseFenceError::Database(error)) => return Err(error.into()),
            }
            // Read after the fence check, which holds the lease row; the upsert can still wait for
            // a release of this follower's directory row, which runs outside the lease.
            // FIXME(AF #441): read with `clock.now(&fence)` once `check_fence_in` returns a lock
            // witness.
            let now = self
                .clock
                .now_unlocked(WaitBound::RowLocksOf(
                    "a tunnel owner release (delete_if_fencing_token)",
                ))
                .map_err(|error| {
                    AsterError::internal_error(format!(
                        "the clock reads a time no database stores: {error}"
                    ))
                })?;
            let row = remote_tunnel_owner::Model {
                remote_node_id,
                runtime_id: self.runtime_id.clone(),
                internal_endpoint: self.internal_endpoint.clone(),
                fencing_token: self.fencing_token.clone(),
                lease_expires_at: lease_expires_at(now),
                updated_at: now,
            };
            let model = remote_tunnel_owner_repo::upsert(txn, row).await?;
            Ok::<_, AsterError>(Some(model.into()))
        })
        .await
    }
}

fn lease_error(error: aster_forge_runtime::RuntimeLeaseStoreError) -> AsterError {
    match error {
        aster_forge_runtime::RuntimeLeaseStoreError::Database(error) => error.into(),
        other => AsterError::database_operation(other.to_string()),
    }
}

fn owner_fenced_error(remote_node_id: i64) -> AsterError {
    crate::errors::storage_driver_error(
        StorageErrorKind::Transient,
        format!("reverse tunnel remote node #{remote_node_id} owner lease was fenced"),
    )
}

/// The runtime lease of one follower's tunnel owner: `<product namespace>.remote_tunnel.node_<id>`
/// (a reverse-DNS segment starts with a letter).
fn owner_lease_id(remote_node_id: i64) -> Result<aster_forge_utils::reverse_dns::ReverseDns> {
    crate::config::PRODUCT_NAMESPACE
        .join(&format!("remote_tunnel.node_{remote_node_id}"))
        .map_err(|error| {
            AsterError::internal_error(format!(
                "invalid tunnel owner lease id for remote node #{remote_node_id}: {error}"
            ))
        })
}

fn lease_expires_at(now: DateTime<Utc>) -> DateTime<Utc> {
    chrono::Duration::from_std(REMOTE_TUNNEL_OWNER_LEASE_TTL)
        .ok()
        .and_then(|ttl| now.checked_add_signed(ttl))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DeploymentProfile};
    use aster_drive_model::entities::managed_follower;
    use sea_orm::{ActiveModelTrait, EntityTrait, Set};

    async fn setup() -> (sea_orm::DatabaseConnection, RuntimeLeaseDbStore, Config) {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("owner directory database should connect")
        .writer()
        .clone();
        let leases = crate::db::connection::migrate(
            &db,
            RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("owner directory migrations should run")
        .runtime_leases;
        managed_follower::ActiveModel {
            id: Set(7),
            name: Set("follower".to_string()),
            base_url: Set(String::new()),
            access_key: Set("access".to_string()),
            secret_key: Set("secret".to_string()),
            is_enabled: Set(true),
            transport_mode: Set(aster_drive_model::types::RemoteNodeTransportMode::ReverseTunnel),
            last_capabilities: Set("{}".to_string()),
            last_probe_error: Set(String::new()),
            last_probe_at: Set(None),
            tunnel_runtime_error: Set(String::new()),
            tunnel_last_handshake_at: Set(None),
            binding_revision: Set(1),
            binding_applied_revision: Set(0),
            created_at: Set(DateTime::UNIX_EPOCH),
            updated_at: Set(DateTime::UNIX_EPOCH),
        }
        .insert(&db)
        .await
        .expect("managed follower should insert");

        let mut config = Config::default();
        config.deployment.profile = DeploymentProfile::Cluster;
        config.deployment.internal_endpoint = "http://primary-a:3000/".to_string();
        config.deployment.internal_proxy_secret =
            "cluster-secret-for-tests-at-least-32-bytes".to_string();
        (db, leases, config)
    }

    #[tokio::test]
    async fn owner_claim_persists_structured_directory_and_renews() {
        let (db, leases, config) = setup().await;
        let directory = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();

        let RemoteTunnelOwnerClaim::Owned(owner) = directory.try_claim(7).await.unwrap() else {
            panic!("first claimant should own the tunnel");
        };
        assert_eq!(owner.runtime_id, directory.runtime_id());
        assert_eq!(owner.internal_endpoint, "http://primary-a:3000");
        assert!(
            directory
                .verify_local_fencing(7, &owner.fencing_token)
                .await
                .unwrap()
        );
        assert!(directory.renew(7).await.unwrap());
    }

    #[tokio::test]
    async fn second_runtime_observes_owner_without_overwriting_it() {
        let (db, leases, config) = setup().await;
        let first = RemoteTunnelOwnerDirectory::from_deployment(
            db.clone(),
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        first.try_claim(7).await.unwrap();

        let RemoteTunnelOwnerClaim::Standby(Some(owner)) = second.try_claim(7).await.unwrap()
        else {
            panic!("second runtime should observe the active owner");
        };
        assert_eq!(owner.runtime_id, first.runtime_id());
        assert!(
            !second
                .verify_local_fencing(7, &owner.fencing_token)
                .await
                .unwrap()
        );
        assert!(!second.renew(7).await.unwrap());
    }

    #[tokio::test]
    async fn release_is_fenced_and_allows_immediate_takeover() {
        let (db, leases, config) = setup().await;
        let first = RemoteTunnelOwnerDirectory::from_deployment(
            db.clone(),
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        first.try_claim(7).await.unwrap();
        first.release(7).await.unwrap();

        assert!(matches!(
            second.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Owned(_)
        ));
        assert!(!first.renew(7).await.unwrap());
    }

    #[tokio::test]
    async fn release_guard_allows_immediate_takeover_after_operation_finishes() {
        let (db, leases, config) = setup().await;
        let first = Arc::new(
            RemoteTunnelOwnerDirectory::from_deployment(
                db.clone(),
                leases.clone(),
                aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
                &config.deployment,
                RuntimeId::generate(),
            )
            .unwrap()
            .unwrap(),
        );
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let RemoteTunnelStreamOwnerClaim::Owned(guard) = first.try_claim_stream(7).await.unwrap()
        else {
            panic!("first streaming claimant should own the tunnel");
        };

        let result = guard
            .run_and_release(async { Ok::<_, AsterError>("connected") })
            .await
            .unwrap();

        assert_eq!(result, "connected");
        assert!(matches!(
            second.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Owned(_)
        ));
    }

    #[tokio::test]
    async fn release_guard_preserves_operation_error_when_release_fails() {
        let (db, leases, config) = setup().await;
        let directory = Arc::new(
            RemoteTunnelOwnerDirectory::from_deployment(
                db.clone(),
                leases.clone(),
                aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
                &config.deployment,
                RuntimeId::generate(),
            )
            .unwrap()
            .unwrap(),
        );
        let RemoteTunnelStreamOwnerClaim::Owned(guard) =
            directory.try_claim_stream(7).await.unwrap()
        else {
            panic!("streaming claimant should own the tunnel");
        };
        db.close().await.unwrap();

        let error = guard
            .run_and_release(async {
                Err::<(), _>(AsterError::validation_error("original connection error"))
            })
            .await
            .expect_err("operation error should be preserved");

        assert_eq!(error.message(), "original connection error");
    }

    #[tokio::test]
    async fn dropping_release_guard_schedules_owner_release() {
        let (db, leases, config) = setup().await;
        let first = Arc::new(
            RemoteTunnelOwnerDirectory::from_deployment(
                db.clone(),
                leases.clone(),
                aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
                &config.deployment,
                RuntimeId::generate(),
            )
            .unwrap()
            .unwrap(),
        );
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let RemoteTunnelStreamOwnerClaim::Owned(guard) = first.try_claim_stream(7).await.unwrap()
        else {
            panic!("first streaming claimant should own the tunnel");
        };

        let entered = Arc::new(tokio::sync::Notify::new());
        let blocker = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn({
            let entered = entered.clone();
            let blocker = blocker.clone();
            async move {
                guard
                    .run_and_release(async move {
                        entered.notify_one();
                        blocker.notified().await;
                        Ok::<_, AsterError>(())
                    })
                    .await
            }
        });
        entered.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    second.try_claim(7).await.unwrap(),
                    RemoteTunnelOwnerClaim::Owned(_)
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop cleanup should release the owner without waiting for lease expiry");
    }

    #[tokio::test]
    async fn cancellation_while_database_release_is_blocked_retries_from_drop() {
        let (db, leases, config) = setup().await;
        let first = Arc::new(
            RemoteTunnelOwnerDirectory::from_deployment(
                db.clone(),
                leases.clone(),
                aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
                &config.deployment,
                RuntimeId::generate(),
            )
            .unwrap()
            .unwrap(),
        );
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db.clone(),
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let RemoteTunnelStreamOwnerClaim::Owned(guard) = first.try_claim_stream(7).await.unwrap()
        else {
            panic!("first streaming claimant should own the tunnel");
        };

        let blocking_transaction = aster_forge_db::transaction::begin(&db)
            .await
            .expect("blocking transaction should reserve the only database connection");
        let operation_finished = Arc::new(tokio::sync::Notify::new());
        let mut task = tokio::spawn({
            let operation_finished = operation_finished.clone();
            async move {
                guard
                    .run_and_release(async move {
                        operation_finished.notify_one();
                        Ok::<_, AsterError>(())
                    })
                    .await
            }
        });
        operation_finished.notified().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut task)
                .await
                .is_err(),
            "release should be waiting for the occupied database connection"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        aster_forge_db::transaction::rollback(blocking_transaction)
            .await
            .expect("blocking transaction should release the database connection");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    second.try_claim(7).await.unwrap(),
                    RemoteTunnelOwnerClaim::Owned(_)
                ) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop retry should release the owner after cancellation during database I/O");
    }

    #[tokio::test]
    async fn release_guard_keeps_owner_until_last_stream_lane_finishes() {
        let (db, leases, config) = setup().await;
        let first = Arc::new(
            RemoteTunnelOwnerDirectory::from_deployment(
                db.clone(),
                leases.clone(),
                aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
                &config.deployment,
                RuntimeId::generate(),
            )
            .unwrap()
            .unwrap(),
        );
        let second = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let RemoteTunnelStreamOwnerClaim::Owned(first_lane) =
            first.try_claim_stream(7).await.unwrap()
        else {
            panic!("first lane should own the tunnel");
        };
        let RemoteTunnelStreamOwnerClaim::Owned(second_lane) =
            first.try_claim_stream(7).await.unwrap()
        else {
            panic!("second lane on the same runtime should share ownership");
        };

        first_lane
            .run_and_release(async { Ok::<_, AsterError>(()) })
            .await
            .unwrap();
        assert!(matches!(
            second.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Standby(_)
        ));

        second_lane
            .run_and_release(async { Ok::<_, AsterError>(()) })
            .await
            .unwrap();
        assert!(matches!(
            second.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Owned(_)
        ));
    }

    #[tokio::test]
    async fn owned_operation_completes_and_standby_is_fenced_before_running() {
        let (db, leases, config) = setup().await;
        let owner = RemoteTunnelOwnerDirectory::from_deployment(
            db.clone(),
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        let standby = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        owner.try_claim(7).await.unwrap();

        assert_eq!(
            owner
                .run_while_owned(7, async { Ok::<_, AsterError>("completed") })
                .await
                .unwrap(),
            "completed"
        );
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_in_operation = ran.clone();
        let error = standby
            .run_while_owned(7, async move {
                ran_in_operation.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await
            .expect_err("standby must be fenced before its operation starts");
        assert!(error.message().contains("owner lease was fenced"));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn current_owner_rejects_directory_and_lease_fencing_mismatch() {
        let (db, leases, config) = setup().await;
        let directory = RemoteTunnelOwnerDirectory::from_deployment(
            db.clone(),
            leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(aster_forge_utils::time::SystemClock)),
            &config.deployment,
            RuntimeId::generate(),
        )
        .unwrap()
        .unwrap();
        directory.try_claim(7).await.unwrap();
        let owner = remote_tunnel_owner::Entity::find_by_id(7)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut active: remote_tunnel_owner::ActiveModel = owner.into();
        active.fencing_token = Set("mismatched-token".to_string());
        active.update(&db).await.unwrap();

        assert!(directory.current_owner(7).await.unwrap().is_none());
        assert!(
            !directory
                .verify_local_fencing(7, directory.fencing_token())
                .await
                .unwrap()
        );
    }
}
