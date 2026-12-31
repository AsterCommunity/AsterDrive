//! Tests for the tunnel owner directory's lease acquisition, fencing and release.

use super::*;
use crate::config::{Config, DeploymentProfile};
use aster_drive_model::entities::managed_follower;
use aster_drive_model::types::RemoteNodeTransportMode;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_utils::time::ManualClock;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};

fn runtime_id(tag: u32) -> RuntimeId {
    RuntimeId::parse(&format!("runtime-{tag:032x}")).expect("valid test runtime id")
}

fn manual_clock() -> (Clock, ManualClock) {
    let manual =
        ManualClock::new(DateTime::from_timestamp(1_800_000_000, 0).expect("valid test time"));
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
    let ready: ForgeReady = aster_drive_migration::Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_master_key(clock.clone()),
    )
    .await
    .expect("owner directory migrations should run");
    let lease_store =
        RuntimeLeaseDbStore::connect(&ready, ()).expect("runtime lease store should connect");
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
        created_at: Set(clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap()),
        updated_at: Set(clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .unwrap()),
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

    fn directory_with_clock(&self, tag: u32, clock: Clock) -> RemoteTunnelOwnerDirectory {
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

    let RemoteTunnelOwnerClaim::Standby(Some(owner)) = second.try_claim(7).await.unwrap() else {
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
    let pending = scenario.spawn(
        "first-claim",
        async move { first_for_task.try_claim(7).await },
    );
    let paused = paused_point
        .reached()
        .await
        .expect("first claim should pause");

    // The lease expires while the first owner is paused; the second takes over and writes.
    fixture.manual.advance(chrono::Duration::seconds(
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

    fixture.manual.advance(chrono::Duration::seconds(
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
    let RemoteTunnelStreamOwnerClaim::Owned(guard) = directory.try_claim_stream(7).await.unwrap()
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
    let RemoteTunnelStreamOwnerClaim::Owned(first_lane) = first.try_claim_stream(7).await.unwrap()
    else {
        panic!("first lane should own the tunnel");
    };
    let RemoteTunnelStreamOwnerClaim::Owned(second_lane) = first.try_claim_stream(7).await.unwrap()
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
