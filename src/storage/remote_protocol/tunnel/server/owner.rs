use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aster_forge_db::clock::Clock;
use aster_forge_runtime::{
    FencedWrite, RuntimeLeaseAcquire, RuntimeLeaseClaim, RuntimeLeaseDbStore, RuntimeLeaseFence,
    RuntimeLeaseFenceError, RuntimeLeaseStoreError,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::reverse_dns::ReverseDns;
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
/// Reverse-DNS lease key prefix for one follower's reverse tunnel ownership.
const REMOTE_TUNNEL_OWNER_LEASE_PREFIX: ReverseDns =
    ReverseDns::new("com.astercosm.drive.remote-tunnel");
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
    lease_store: RuntimeLeaseDbStore,
    clock: Clock,
    runtime_id: RuntimeId,
    internal_endpoint: String,
    proxy_secret: String,
    stream_claims: Arc<tokio::sync::Mutex<HashMap<i64, RemoteTunnelStreamClaimCounter>>>,
    /// Fences of the leases this process acquired, keyed by remote node. Each fence carries the
    /// generation that guards directory writes against a stale owner.
    fences: Arc<Mutex<HashMap<i64, RuntimeLeaseFence>>>,
}

impl RemoteTunnelOwnerDirectory {
    /// Builds the directory for this runtime; `None` when the internal proxy
    /// is disabled (single-node deployments run without lease management).
    /// Errors on an unusable `internal_endpoint`.
    pub fn from_deployment(
        db: sea_orm::DatabaseConnection,
        deployment: &DeploymentConfig,
        runtime_id: RuntimeId,
        lease_store: RuntimeLeaseDbStore,
        clock: Clock,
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

        Ok(Some(Self {
            db,
            lease_store,
            clock,
            runtime_id,
            internal_endpoint: normalized_endpoint,
            proxy_secret: deployment.internal_proxy_secret.clone(),
            stream_claims: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            fences: Arc::new(Mutex::new(HashMap::new())),
        }))
    }

    /// Identifier of this runtime.
    pub fn runtime_id(&self) -> &str {
        self.runtime_id.as_str()
    }

    /// Internal endpoint other primaries proxy tunnel traffic through.
    pub fn internal_endpoint(&self) -> &str {
        &self.internal_endpoint
    }

    /// Fencing token minted for this runtime instance.
    pub fn fencing_token(&self) -> &str {
        self.runtime_id.as_str()
    }

    /// Shared secret signing proxy requests between primaries.
    pub fn proxy_secret(&self) -> &str {
        &self.proxy_secret
    }

    /// Whether `owner` was issued by this exact directory instance (matching
    /// runtime id and fencing token).
    pub fn is_local_owner(&self, owner: &RemoteTunnelOwnerLease) -> bool {
        owner.runtime_id == self.runtime_id.as_str()
            && owner.fencing_token == self.fencing_token()
    }

    /// Tries to acquire the tunnel owner lease for one follower in the shared
    /// database, returning the standby view of the current owner when someone
    /// else holds it.
    pub async fn try_claim(&self, remote_node_id: i64) -> Result<RemoteTunnelOwnerClaim> {
        let lease_id = owner_lease_id(remote_node_id)?;
        let claim = RuntimeLeaseClaim {
            lease_id: &lease_id,
            owner_id: &self.runtime_id,
            ttl: REMOTE_TUNNEL_OWNER_LEASE_TTL,
        };

        match self
            .lease_store
            .try_acquire(claim)
            .await
            .map_err(map_lease_error)?
        {
            RuntimeLeaseAcquire::Acquired { generation } => {
                let fence = RuntimeLeaseFence {
                    lease_id,
                    owner_id: self.runtime_id.clone(),
                    generation,
                };
                self.remember_fence(remote_node_id, fence.clone());
                aster_forge_db::pause_point!("remote_tunnel_owner.before_persist");
                match self.persist_owner(remote_node_id, &fence).await? {
                    PersistOwner::Persisted(owner) => Ok(RemoteTunnelOwnerClaim::Owned(owner)),
                    PersistOwner::Fenced => {
                        self.forget_fence(remote_node_id);
                        Ok(RemoteTunnelOwnerClaim::Standby(
                            self.current_owner(remote_node_id).await?,
                        ))
                    }
                }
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
        let Some(fence) = self.remembered_fence(remote_node_id) else {
            return Ok(false);
        };
        match self
            .lease_store
            .renew(&fence, REMOTE_TUNNEL_OWNER_LEASE_TTL)
            .await
            .map_err(map_lease_error)?
        {
            FencedWrite::Applied => {}
            FencedWrite::Fenced => {
                self.forget_fence(remote_node_id);
                return Ok(false);
            }
        }

        aster_forge_db::pause_point!("remote_tunnel_owner.before_persist");
        match self.persist_owner(remote_node_id, &fence).await? {
            PersistOwner::Persisted(_) => Ok(true),
            PersistOwner::Fenced => {
                self.forget_fence(remote_node_id);
                Ok(false)
            }
        }
    }

    /// Releases the owner lease for one follower, allowing immediate takeover
    /// by another runtime. Fenced by this runtime's acquisition generation.
    pub async fn release(&self, remote_node_id: i64) -> Result<()> {
        let Some(fence) = self.local_fence(remote_node_id).await? else {
            return Ok(());
        };
        let lease_store = self.lease_store.clone();
        let fencing_token = self.fencing_token().to_owned();
        aster_forge_db::transaction::with_transaction(&self.db, async |txn| {
            match lease_store.check_fence_in(txn, &fence).await {
                Ok(_locked) => {}
                Err(RuntimeLeaseFenceError::Superseded { .. }) => {
                    return Err(owner_fenced_error(remote_node_id));
                }
                Err(RuntimeLeaseFenceError::Database(error)) => {
                    return Err(AsterError::from(error));
                }
            }
            remote_tunnel_owner_repo::delete_if_fencing_token(
                txn,
                remote_node_id,
                &fencing_token,
            )
            .await?;
            Ok::<(), AsterError>(())
        })
        .await?;
        lease_store
            .release(&fence)
            .await
            .map_err(map_lease_error)?;
        self.forget_fence(remote_node_id);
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
    /// when no valid, unexpired lease exists or the persisted directory row
    /// does not match the lease holder.
    pub async fn current_owner(
        &self,
        remote_node_id: i64,
    ) -> Result<Option<RemoteTunnelOwnerLease>> {
        let lease_id = owner_lease_id(remote_node_id)?;
        let Some(holder) = self
            .lease_store
            .current_holder(&lease_id)
            .await
            .map_err(map_lease_error)?
        else {
            return Ok(None);
        };
        let Some(owner) =
            remote_tunnel_owner_repo::find_by_remote_node_id(&self.db, remote_node_id).await?
        else {
            return Ok(None);
        };
        if owner.runtime_id != holder.owner_id
            || owner.fencing_token != holder.owner_id
            || owner.internal_endpoint.trim().is_empty()
        {
            return Ok(None);
        }
        Ok(Some(RemoteTunnelOwnerLease {
            remote_node_id: owner.remote_node_id,
            runtime_id: owner.runtime_id,
            internal_endpoint: owner.internal_endpoint,
            fencing_token: owner.fencing_token,
            lease_expires_at: holder.expires_at,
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

    fn remember_fence(&self, remote_node_id: i64, fence: RuntimeLeaseFence) {
        let mut fences = self
            .fences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fences.insert(remote_node_id, fence);
    }

    fn remembered_fence(&self, remote_node_id: i64) -> Option<RuntimeLeaseFence> {
        let fences = self
            .fences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fences.get(&remote_node_id).cloned()
    }

    fn forget_fence(&self, remote_node_id: i64) {
        let mut fences = self
            .fences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        fences.remove(&remote_node_id);
    }

    async fn local_fence(&self, remote_node_id: i64) -> Result<Option<RuntimeLeaseFence>> {
        if let Some(fence) = self.remembered_fence(remote_node_id) {
            return Ok(Some(fence));
        }
        let lease_id = owner_lease_id(remote_node_id)?;
        let Some(holder) = self
            .lease_store
            .current_holder(&lease_id)
            .await
            .map_err(map_lease_error)?
        else {
            return Ok(None);
        };
        if holder.owner_id != self.runtime_id.as_str() {
            return Ok(None);
        }
        Ok(Some(RuntimeLeaseFence {
            lease_id,
            owner_id: self.runtime_id.clone(),
            generation: holder.generation,
        }))
    }

    /// Writes the owner directory row in the same transaction as a lease fence check, reading the
    /// clock after the lease row lock; returns [`PersistOwner::Fenced`] when the fence was
    /// superseded and the row was not written.
    async fn persist_owner(
        &self,
        remote_node_id: i64,
        fence: &RuntimeLeaseFence,
    ) -> Result<PersistOwner> {
        let lease_store = self.lease_store.clone();
        let clock = self.clock.clone();
        let runtime_id = self.runtime_id.as_str().to_owned();
        let internal_endpoint = self.internal_endpoint.clone();
        let fencing_token = self.fencing_token().to_owned();
        let outcome = aster_forge_db::transaction::with_transaction(&self.db, async |txn| {
            let locked = match lease_store.check_fence_in(txn, fence).await {
                Ok(locked) => locked,
                Err(RuntimeLeaseFenceError::Superseded { .. }) => {
                    return Ok(PersistOwner::Fenced);
                }
                Err(RuntimeLeaseFenceError::Database(error)) => {
                    return Err(AsterError::from(error));
                }
            };
            let now = clock
                .now(&locked)
                .map_err(|problem| AsterError::internal_error(problem.to_string()))?;
            let model = remote_tunnel_owner_repo::upsert(
                txn,
                remote_tunnel_owner::Model {
                    remote_node_id,
                    runtime_id,
                    internal_endpoint,
                    fencing_token,
                    lease_expires_at: aster_forge_runtime::runtime_lease_expires_at(
                        now,
                        REMOTE_TUNNEL_OWNER_LEASE_TTL,
                    ),
                    updated_at: now,
                },
            )
            .await?;
            Ok(PersistOwner::Persisted(model.into()))
        })
        .await?;
        Ok(outcome)
    }
}

enum PersistOwner {
    Persisted(RemoteTunnelOwnerLease),
    Fenced,
}

fn owner_fenced_error(remote_node_id: i64) -> AsterError {
    crate::errors::storage_driver_error(
        StorageErrorKind::Transient,
        format!("reverse tunnel remote node #{remote_node_id} owner lease was fenced"),
    )
}

fn map_lease_error(error: RuntimeLeaseStoreError) -> AsterError {
    match error {
        RuntimeLeaseStoreError::GenerationExhausted => {
            AsterError::internal_error("runtime lease generation is exhausted")
        }
        RuntimeLeaseStoreError::Clock(problem) => {
            AsterError::internal_error(format!("runtime lease clock error: {problem}"))
        }
        RuntimeLeaseStoreError::Database(error) => AsterError::from(error),
    }
}

fn owner_lease_id(remote_node_id: i64) -> Result<ReverseDns> {
    REMOTE_TUNNEL_OWNER_LEASE_PREFIX
        .join(&format!("node-{remote_node_id}"))
        .map_err(|error| AsterError::internal_error(format!("invalid tunnel lease id: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DeploymentProfile};
    use aster_drive_model::entities::managed_follower;
    use aster_drive_model::types::RemoteNodeTransportMode;
    use aster_forge_db::schema::{ForgeStore as _, ForgeReady};
    use aster_forge_utils::time::ManualClock;
    use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

    fn runtime_id(tag: u32) -> RuntimeId {
        RuntimeId::parse(&format!("runtime-{tag:032x}")).expect("valid test runtime id")
    }

    fn manual_clock() -> (Clock, ManualClock) {
        let manual = ManualClock::new(
            DateTime::from_timestamp(1_800_000_000, 0).expect("valid test time"),
        );
        (Clock::new(Arc::new(manual.clone())), manual)
    }

    struct Fixture {
        db: DatabaseConnection,
        config: Config,
        lease_store: RuntimeLeaseDbStore,
        clock: Clock,
        manual: ManualClock,
    }

    async fn setup() -> Fixture {
        let (clock, manual) = manual_clock();
        let writer = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("owner directory database should open");
        let db = writer.writer().clone();
        let ready: ForgeReady = aster_drive_migration::Migrator::run(&db, clock.clone())
            .await
            .expect("owner directory migrations should run");
        let lease_store = RuntimeLeaseDbStore::connect(&ready, ())
            .expect("runtime lease store should connect");
        managed_follower::ActiveModel {
            id: Set(7),
            name: Set("follower".to_string()),
            base_url: Set(String::new()),
            access_key: Set("access".to_string()),
            secret_key: Set("secret".to_string()),
            is_enabled: Set(true),
            transport_mode: Set(RemoteNodeTransportMode::ReverseTunnel),
            last_capabilities: Set("{}".to_string()),
            last_probe_error: Set(String::new()),
            last_probe_at: Set(None),
            tunnel_runtime_error: Set(String::new()),
            tunnel_last_handshake_at: Set(None),
            binding_revision: Set(1),
            binding_applied_revision: Set(0),
            created_at: Set(clock.now_unlocked(aster_forge_db::clock::WaitBound::NoLock).unwrap()),
            updated_at: Set(clock.now_unlocked(aster_forge_db::clock::WaitBound::NoLock).unwrap()),
        }
        .insert(&db)
        .await
        .expect("managed follower should insert");

        let mut config = Config::default();
        config.deployment.profile = DeploymentProfile::Cluster;
        config.deployment.internal_endpoint = "http://primary-a:3000/".to_string();
        config.deployment.internal_proxy_secret =
            "cluster-secret-for-tests-at-least-32-bytes".to_string();
        Fixture {
            db,
            config,
            lease_store,
            clock,
            manual,
        }
    }

    impl Fixture {
        fn directory(&self, tag: u32) -> RemoteTunnelOwnerDirectory {
            self.directory_with_clock(tag, self.clock.clone())
        }

        fn directory_with_clock(
            &self,
            tag: u32,
            clock: Clock,
        ) -> RemoteTunnelOwnerDirectory {
            RemoteTunnelOwnerDirectory::from_deployment(
                self.db.clone(),
                &self.config.deployment,
                runtime_id(tag),
                self.lease_store.clone(),
                clock,
            )
            .expect("tunnel directory should build")
            .expect("cluster deployment enables the internal proxy")
        }
    }

    #[tokio::test]
    async fn owner_claim_persists_structured_directory_and_renews() {
        let fixture = setup().await;
        let directory = fixture.directory(1);

        let RemoteTunnelOwnerClaim::Owned(owner) = directory.try_claim(7).await.unwrap() else {
            panic!("first claimant should own the tunnel");
        };
        assert_eq!(owner.runtime_id, runtime_id(1).as_str());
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
        let fixture = setup().await;
        let first = fixture.directory(1);
        let second = fixture.directory(2);
        first.try_claim(7).await.unwrap();

        let RemoteTunnelOwnerClaim::Standby(Some(owner)) = second.try_claim(7).await.unwrap()
        else {
            panic!("second runtime should observe the active owner");
        };
        assert_eq!(owner.runtime_id, runtime_id(1).as_str());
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
        let fixture = setup().await;
        let first = fixture.directory(1);
        let second = fixture.directory(2);
        first.try_claim(7).await.unwrap();
        first.release(7).await.unwrap();

        assert!(matches!(
            second.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Owned(_)
        ));
        assert!(!first.renew(7).await.unwrap());
    }

    #[tokio::test]
    async fn takeover_after_expiry_replaces_owner_and_fences_the_old_owner_row_write() {
        let fixture = setup().await;
        let first = fixture.directory(1);
        let second = fixture.directory(2);

        // The first owner acquires and pauses before writing its directory row.
        let scenario = aster_forge_db::testing::interleave::Scenario::new();
        let paused_point = scenario
            .arm("remote_tunnel_owner.before_persist")
            .expect("pause point should arm");
        let first_for_task = first.clone();
        let pending = scenario.spawn("first-claim", async move {
            first_for_task.try_claim(7).await
        });
        let paused = paused_point.reached().await.expect("first claim should pause");

        // The lease expires while the first owner is paused; the second takes over and writes.
        fixture
            .manual
            .advance(chrono::Duration::seconds(
                REMOTE_TUNNEL_OWNER_LEASE_TTL.as_secs() as i64 + 1,
            ));
        let RemoteTunnelOwnerClaim::Owned(owner_b) = second.try_claim(7).await.unwrap() else {
            panic!("second runtime should take over the expired lease");
        };
        assert_eq!(owner_b.runtime_id, runtime_id(2).as_str());

        paused.release();
        let first_outcome = pending
            .join()
            .await
            .expect("scenario task should join")
            .expect("first claim should complete");
        assert!(
            matches!(first_outcome, RemoteTunnelOwnerClaim::Standby(Some(ref owner)) if owner.runtime_id == runtime_id(2).as_str()),
            "the superseded owner must observe the new owner instead of overwriting it"
        );
        let current = second.current_owner(7).await.unwrap().unwrap();
        assert_eq!(current.runtime_id, runtime_id(2).as_str());
        assert_eq!(current.fencing_token, owner_b.fencing_token);
    }

    #[tokio::test]
    async fn current_owner_is_none_at_the_exact_expiry_boundary() {
        let fixture = setup().await;
        let owner = fixture.directory(1);
        assert!(matches!(
            owner.try_claim(7).await.unwrap(),
            RemoteTunnelOwnerClaim::Owned(_)
        ));

        fixture
            .manual
            .advance(chrono::Duration::seconds(
                REMOTE_TUNNEL_OWNER_LEASE_TTL.as_secs() as i64 - 1,
            ));
        assert!(
            owner.current_owner(7).await.unwrap().is_some(),
            "one second before expiry the owner is still current"
        );
        fixture.manual.advance(chrono::Duration::seconds(1));
        assert!(
            owner.current_owner(7).await.unwrap().is_none(),
            "expires_at == now means no owner"
        );
    }

    #[tokio::test]
    async fn release_guard_allows_immediate_takeover_after_operation_finishes() {
        let fixture = setup().await;
        let first = Arc::new(fixture.directory(1));
        let second = fixture.directory(2);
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
        let fixture = setup().await;
        let directory = Arc::new(fixture.directory(1));
        let RemoteTunnelStreamOwnerClaim::Owned(guard) =
            directory.try_claim_stream(7).await.unwrap()
        else {
            panic!("streaming claimant should own the tunnel");
        };
        fixture.db.close().await.unwrap();

        let error = guard
            .run_and_release(async {
                Err::<(), _>(AsterError::validation_error("original connection error"))
            })
            .await
            .expect_err("operation error should be preserved");

        assert_eq!(error.message(), "original connection error");
    }

    #[tokio::test]
    async fn release_guard_keeps_owner_until_last_stream_lane_finishes() {
        let fixture = setup().await;
        let first = Arc::new(fixture.directory(1));
        let second = fixture.directory(2);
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
        let fixture = setup().await;
        let owner = fixture.directory(1);
        let standby = fixture.directory(2);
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
        let fixture = setup().await;
        let directory = fixture.directory(1);
        directory.try_claim(7).await.unwrap();
        let owner = remote_tunnel_owner::Entity::find_by_id(7)
            .one(&fixture.db)
            .await
            .unwrap()
            .unwrap();
        let mut active: remote_tunnel_owner::ActiveModel = owner.into();
        active.fencing_token = Set("mismatched-token".to_string());
        active.update(&fixture.db).await.unwrap();

        assert!(directory.current_owner(7).await.unwrap().is_none());
        assert!(
            !directory
                .verify_local_fencing(7, directory.fencing_token())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cancellation_while_database_release_is_blocked_retries_from_drop() {
        let fixture = setup().await;
        let first = Arc::new(fixture.directory(1));
        let second = fixture.directory(2);
        let RemoteTunnelStreamOwnerClaim::Owned(guard) = first.try_claim_stream(7).await.unwrap()
        else {
            panic!("first streaming claimant should own the tunnel");
        };

        let blocking_transaction = aster_forge_db::transaction::begin_write(&fixture.db)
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
    async fn dropping_release_guard_schedules_owner_release() {
        let fixture = setup().await;
        let first = Arc::new(fixture.directory(1));
        let second = fixture.directory(2);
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
}
