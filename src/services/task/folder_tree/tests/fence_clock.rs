//! The trash purge fence reads its decision time after its scope and task-row locks: a lease
//! that expires while the fence waits for them counts as lost.

use super::*;
use crate::api::api_error_code::ApiErrorCode;
use crate::services::files::trash::coordination::fence_purge_on;
use aster_forge_db::interleave::Scenario;
use aster_forge_db::transaction;
use aster_forge_utils::time::{ManualClock, SystemClock, TimeSource as _};

#[tokio::test]
async fn purge_lease_that_expires_while_the_fence_waits_counts_as_lost() {
    let state = build_test_state().await;
    let (user, _) = insert_test_user_and_root(&state, "fence-wait", None).await;
    let scope = WorkspaceStorageScope::Personal { user_id: user.id };
    let task = crate::services::task::trash::create_trash_purge_all_task_in_scope(&state, scope)
        .await
        .unwrap();
    let (task, context) = claim_task_with_context(&state, task.id).await;
    let lease = context.lease_guard().lease();
    let clock = ManualClock::new(SystemClock.now());
    let forge_clock = aster_forge_db::clock::Clock::new(std::sync::Arc::new(clock.clone()));
    let mut active: background_task::ActiveModel = task.into();
    active.lease_expires_at = Set(Some(clock.now() + chrono::Duration::seconds(30)));
    active.update(state.writer_db()).await.unwrap();

    // Control: inside the lease the fence admits the worker.
    clock.advance(chrono::Duration::seconds(29));
    let txn = transaction::begin(state.writer_db()).await.unwrap();
    fence_purge_on(&txn, scope.into(), lease, &forge_clock)
        .await
        .unwrap();
    transaction::rollback(txn).await.unwrap();

    let scenario = Scenario::new();
    let before_lock = scenario.arm("trash_fence.before_scope_lock").unwrap();
    let fence = scenario.spawn("fence", {
        let db = state.writer_db().clone();
        let forge_clock = forge_clock.clone();
        async move {
            let txn = transaction::begin(&db).await.unwrap();
            let result = fence_purge_on(&txn, scope.into(), lease, &forge_clock).await;
            transaction::rollback(txn).await.unwrap();
            result
        }
    });
    let paused = before_lock.reached().await.unwrap();
    clock.advance(chrono::Duration::seconds(2));
    paused.release();
    let error = fence
        .join()
        .await
        .unwrap()
        .expect_err("a lease that expired during the wait must be lost");
    assert_eq!(error.api_error_code(), ApiErrorCode::TaskLeaseLost);
}
