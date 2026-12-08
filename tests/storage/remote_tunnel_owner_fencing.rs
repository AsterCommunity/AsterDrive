//! Reverse-tunnel owner directory writes are fenced on the runtime lease: a takeover between a
//! lease step (acquire or renew) and the directory write leaves the new owner's row in place,
//! and the lease's own expiry decides when an owner stops being observable.

use std::sync::Arc;

use aster_drive::runtime::PrimaryAppState;
use aster_drive::storage::remote_protocol::tunnel::server::{
    RemoteTunnelOwnerClaim, RemoteTunnelOwnerDirectory,
};
use aster_drive_model::entities::{managed_follower, remote_tunnel_owner};
use aster_forge_db::interleave::Scenario;
use aster_forge_db::schema::ForgeStore;
use aster_forge_runtime::RuntimeLeaseDbStore;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::ManualClock;
use chrono::{TimeDelta, Utc};
use sea_orm::{ActiveModelTrait, EntityTrait, Set};

use crate::common;

const FOLLOWER_ID: i64 = 7;
const BEFORE_DIRECTORY_WRITE: &str = "remote_tunnel_owner.before_directory_write";
/// `REMOTE_TUNNEL_OWNER_LEASE_TTL`: the owner lease's lifetime after an acquisition or renewal.
const LEASE_TTL: TimeDelta = TimeDelta::seconds(45);

/// A fixed wall-clock start for the fixture (the lease store reads only its manual clock).
fn fixture_time() -> chrono::DateTime<Utc> {
    chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("fixture time is representable")
}

struct Fixture {
    state: PrimaryAppState,
    clock: ManualClock,
    leases: RuntimeLeaseDbStore,
}

impl Fixture {
    /// A migrated database with one reverse-tunnel follower and a lease store on a clock the
    /// test moves.
    async fn new() -> Self {
        let state = common::setup().await;
        let clock = ManualClock::new(fixture_time());
        let ready = aster_drive_migration::run(state.writer_db())
            .await
            .expect("migrations should be current")
            .with_clock(aster_forge_db::clock::Clock::new(Arc::new(clock.clone())));
        let leases = RuntimeLeaseDbStore::connect(&ready).expect("lease store should connect");
        let now = fixture_time();
        managed_follower::ActiveModel {
            id: Set(FOLLOWER_ID),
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
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(state.writer_db())
        .await
        .expect("managed follower should insert");
        Self {
            state,
            clock,
            leases,
        }
    }

    fn directory(&self, endpoint: &str) -> RemoteTunnelOwnerDirectory {
        let mut config = aster_drive::config::Config::default();
        config.deployment.profile = aster_drive::config::DeploymentProfile::Cluster;
        config.deployment.internal_endpoint = endpoint.to_string();
        config.deployment.internal_proxy_secret =
            "cluster-secret-for-tests-at-least-32-bytes".to_string();
        RemoteTunnelOwnerDirectory::from_deployment(
            self.state.writer_db().clone(),
            self.leases.clone(),
            aster_forge_db::clock::Clock::new(Arc::new(self.clock.clone())),
            &config.deployment,
            RuntimeId::generate(),
        )
        .expect("cluster deployment should build a directory")
        .expect("the internal proxy is enabled")
    }

    async fn directory_row(&self) -> remote_tunnel_owner::Model {
        remote_tunnel_owner::Entity::find_by_id(FOLLOWER_ID)
            .one(self.state.writer_db())
            .await
            .unwrap()
            .expect("an owner row should exist")
    }
}

#[tokio::test]
async fn takeover_between_acquisition_and_directory_write_keeps_the_new_owners_row() {
    let fixture = Fixture::new().await;
    let former = fixture.directory("http://primary-a:3000");
    let successor = fixture.directory("http://primary-b:3000");
    let scenario = Scenario::new();
    let before_write = scenario.arm(BEFORE_DIRECTORY_WRITE).unwrap();

    // The former owner acquires the lease, then stalls before writing its directory row.
    let claim = scenario.spawn("former claim", {
        let former = former.clone();
        async move { former.try_claim(FOLLOWER_ID).await }
    });
    let stalled = before_write.reached().await.unwrap();

    // Its lease expires and the successor takes over and writes its own row.
    fixture.clock.advance(LEASE_TTL + TimeDelta::seconds(1));
    let RemoteTunnelOwnerClaim::Owned(owner) = successor.try_claim(FOLLOWER_ID).await.unwrap()
    else {
        panic!("the successor should take the expired lease over");
    };
    assert_eq!(owner.runtime_id, successor.runtime_id());

    stalled.release();
    let RemoteTunnelOwnerClaim::Standby(observed) = claim.join().await.unwrap().unwrap() else {
        panic!("a superseded acquisition must not report ownership");
    };
    assert_eq!(
        observed.map(|owner| owner.runtime_id),
        Some(successor.runtime_id().to_string())
    );
    let row = fixture.directory_row().await;
    assert_eq!(row.runtime_id, successor.runtime_id());
    assert_eq!(row.internal_endpoint, "http://primary-b:3000");
    assert_eq!(
        successor
            .current_owner(FOLLOWER_ID)
            .await
            .unwrap()
            .map(|owner| owner.runtime_id),
        Some(successor.runtime_id().to_string())
    );
    assert!(!former.renew(FOLLOWER_ID).await.unwrap());
}

#[tokio::test]
async fn takeover_between_renewal_and_directory_write_keeps_the_new_owners_row() {
    let fixture = Fixture::new().await;
    let former = fixture.directory("http://primary-a:3000");
    let successor = fixture.directory("http://primary-b:3000");
    assert!(matches!(
        former.try_claim(FOLLOWER_ID).await.unwrap(),
        RemoteTunnelOwnerClaim::Owned(_)
    ));
    let scenario = Scenario::new();
    let before_write = scenario.arm(BEFORE_DIRECTORY_WRITE).unwrap();

    // The former owner renews, then stalls before rewriting its row.
    let renewal = scenario.spawn("former renewal", {
        let former = former.clone();
        async move { former.renew(FOLLOWER_ID).await }
    });
    let stalled = before_write.reached().await.unwrap();

    fixture.clock.advance(LEASE_TTL + TimeDelta::seconds(1));
    assert!(matches!(
        successor.try_claim(FOLLOWER_ID).await.unwrap(),
        RemoteTunnelOwnerClaim::Owned(_)
    ));

    stalled.release();
    assert!(
        !renewal.join().await.unwrap().unwrap(),
        "a renewal superseded before its directory write reports the lease lost"
    );
    assert_eq!(
        fixture.directory_row().await.runtime_id,
        successor.runtime_id()
    );
    assert!(!former.renew(FOLLOWER_ID).await.unwrap());
}

#[tokio::test]
async fn owner_is_not_observable_from_the_exact_lease_expiry() {
    let fixture = Fixture::new().await;
    let owner = fixture.directory("http://primary-a:3000");
    // The manual clock has not moved since the fixture set it.
    let acquired_at = fixture_time();
    let RemoteTunnelOwnerClaim::Owned(_) = owner.try_claim(FOLLOWER_ID).await.unwrap() else {
        panic!("the first claimant should own the tunnel");
    };
    let expires_at = acquired_at + LEASE_TTL;

    fixture.clock.set(expires_at - TimeDelta::microseconds(1));
    let observed = owner
        .current_owner(FOLLOWER_ID)
        .await
        .unwrap()
        .expect("the owner is observable until its lease expires");
    assert_eq!(observed.lease_expires_at, expires_at);

    fixture.clock.set(expires_at);
    assert!(
        owner.current_owner(FOLLOWER_ID).await.unwrap().is_none(),
        "expires_at == now means the lease has no holder"
    );
    // The directory row is still there; only the lease decides ownership.
    assert_eq!(fixture.directory_row().await.runtime_id, owner.runtime_id());
}
