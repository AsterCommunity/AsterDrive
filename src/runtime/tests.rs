use super::{PrimaryAppState, SharedRuntimeState, StorageConnectorRuntimeState};
use std::sync::Arc;

async fn setup_state() -> PrimaryAppState {
    crate::runtime::test_support::primary_state().await
}

#[tokio::test]
async fn primary_state_follower_view_shares_runtime_dependencies() {
    let state = setup_state().await;
    let follower = state.follower_view();

    assert!(Arc::ptr_eq(
        &state.driver_registry,
        follower.driver_registry()
    ));
    assert!(Arc::ptr_eq(
        &state.runtime_config,
        follower.runtime_config()
    ));
    assert!(Arc::ptr_eq(
        &state.policy_snapshot,
        follower.policy_snapshot()
    ));
    assert!(Arc::ptr_eq(&state.config, follower.config()));
    assert!(Arc::ptr_eq(&state.cache, follower.cache()));
    assert!(Arc::ptr_eq(
        &state.audit_health_checkpoint,
        SharedRuntimeState::audit_health_checkpoint(&follower)
    ));
    assert_eq!(
        state.writer_db().get_database_backend(),
        follower.writer_db().get_database_backend()
    );
    assert_eq!(
        state.reader_db().get_database_backend(),
        follower.reader_db().get_database_backend()
    );
    assert_eq!(
        StorageConnectorRuntimeState::writer_db(&state).get_database_backend(),
        StorageConnectorRuntimeState::writer_db(&follower).get_database_backend()
    );
    assert_eq!(
        SharedRuntimeState::reader_db(&state).get_database_backend(),
        SharedRuntimeState::reader_db(&follower).get_database_backend()
    );
}
