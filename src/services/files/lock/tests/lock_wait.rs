//! A lock check reads its decision time after the locks it waits for: a lock that expires while
//! the check waits for the workspace namespace counts as expired.

use super::*;
use aster_forge_utils::time::{Clock as _, ManualClock, SystemClock};

#[tokio::test]
async fn lock_that_expires_during_the_namespace_wait_counts_as_expired() {
    let fixture = build_lock_test_fixture_with_pool_size(4).await;
    let clock = ManualClock::new(SystemClock.now());
    let workspace = LockWorkspace::Personal {
        user_id: fixture.user.id,
    };
    acquire_on(
        fixture.state.writer_db(),
        &clock,
        LockTarget {
            workspace,
            root: LockRoot::File {
                file_id: fixture.file.id,
            },
            depth: LockDepth::Resource,
        },
        LockMode::Exclusive,
        LockOrigin::Product,
        Some(fixture.user.id),
        None,
        Some(Duration::seconds(60)),
        Some("/docs/lock-target.txt".to_string()),
    )
    .await
    .expect("the product lock should acquire");

    // Control: before expiry the lock blocks the mutation.
    clock.advance(Duration::seconds(59));
    assert!(matches!(
        enforce_file_mutation(
            fixture.state.writer_db(),
            &fixture.file,
            &SubmittedLockCredentials::none(),
            &clock,
        )
        .await,
        Err(crate::errors::AsterError::ResourceLocked(_))
    ));

    // Hold the workspace namespace, let the check start and wait for it, then expire the lock
    // while it waits.
    let holder = aster_forge_db::transaction::begin(fixture.state.writer_db())
        .await
        .expect("the holder transaction should begin");
    lock_workspace_for_mutation_on(&holder, workspace)
        .await
        .expect("the holder should take the namespace");
    let waiter = {
        let db = fixture.state.writer_db().clone();
        let file = fixture.file.clone();
        let clock = clock.clone();
        tokio::spawn(async move {
            enforce_file_mutation(&db, &file, &SubmittedLockCredentials::none(), &clock).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !waiter.is_finished(),
        "the check must wait for the namespace held by the other transaction"
    );
    clock.advance(Duration::seconds(2));
    aster_forge_db::transaction::commit(holder)
        .await
        .expect("the holder should commit");

    tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("the waiting check should finish once the namespace is released")
        .expect("the waiting check should not panic")
        .expect("a lock that expired during the wait must not block the mutation");
}
