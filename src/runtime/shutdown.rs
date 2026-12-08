//! Product shutdown audit behavior used by the Forge runtime graph.

use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit;

/// 记录服务器关闭事件。
pub async fn record_server_shutdown<S: SharedRuntimeState>(state: &S) {
    // Idempotent fallback for server termination paths that did not receive an OS signal.
    state.runtime_config().refresh_coordinator().close();
    audit::log(
        state,
        &audit::AuditContext::system(),
        audit::AuditAction::ServerShutdown,
        audit::AuditEntityType::SystemConfig,
        None,
        None,
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::record_server_shutdown;
    use crate::runtime::FollowerAppState;

    use std::sync::Arc;

    async fn follower_state() -> (FollowerAppState, sea_orm::DatabaseConnection) {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap()
        .writer()
        .clone();
        let forge_stores = crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            &aster_forge_crypto::MasterKey::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap();

        let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .expect("runtime config should load");
        let cache = aster_forge_cache::create_cache(
            &aster_forge_cache::CacheConfig {
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("the test cache should build");

        let state = FollowerAppState {
            forge_stores: forge_stores.clone(),
            binding_health: Default::default(),
            audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
            db_handles: aster_forge_db::DbHandles::single(db.clone()),
            driver_registry: Arc::new(
                crate::storage::DriverRegistry::noop()
                    .expect("built-in storage connector registry"),
            ),
            runtime_config,
            policy_snapshot: Arc::new(crate::storage::PolicySnapshot::new()),
            config: Arc::new(crate::config::Config::default()),
            cache,
            config_sync: aster_forge_config::ConfigSyncRuntime::disabled_for_test(
                crate::config::PRODUCT_NAMESPACE,
            ),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
        };

        (state, db)
    }

    async fn audit_action_count(
        store: &aster_forge_audit::AuditLogStore,
        action: aster_drive_model::types::AuditAction,
    ) -> usize {
        crate::runtime::test_support::audit_entries(store, Some(action))
            .await
            .len()
    }

    #[tokio::test]
    async fn follower_shutdown_audit_records_server_shutdown() {
        let (state, _db) = follower_state().await;

        record_server_shutdown(&state).await;
        crate::services::ops::audit::flush(&state).await.unwrap();
        assert!(state.runtime_config.refresh_coordinator().is_closed());

        assert_eq!(
            audit_action_count(
                &state.forge_stores.audit_logs,
                aster_drive_model::types::AuditAction::ServerShutdown
            )
            .await,
            1
        );
    }
}
