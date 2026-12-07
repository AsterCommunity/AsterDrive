//! 运行时子模块：`startup`。
mod common;
mod follower;
mod primary;

use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit;

pub use common::{InitializedDatabase, initialize_database_state};
pub use follower::{PreparedFollowerRuntime, prepare_follower};
pub use primary::prepare_primary;

/// 记录服务器启动事件。
pub async fn record_server_start<S: SharedRuntimeState>(state: &S) {
    audit::log(
        state,
        &audit::AuditContext::system(),
        audit::AuditAction::ServerStart,
        audit::AuditEntityType::SystemConfig,
        None,
        None,
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::record_server_start;
    use crate::runtime::FollowerAppState;
    use aster_drive_migration::Migrator;
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use std::sync::Arc;

    async fn follower_state() -> (FollowerAppState, sea_orm::DatabaseConnection) {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            }, &aster_drive_metrics::NoopMetrics::arc())
        .await
        .unwrap().writer().clone();
        crate::db::connection::migrate(&db, aster_forge_utils::id::RuntimeId::generate()).await.unwrap();

        let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
        runtime_config
            .reload(&db)
            .await
            .expect("runtime config should load");
        let cache = aster_forge_cache::create_cache(&aster_forge_cache::CacheConfig {
            ..Default::default()
        })
        .await;

        let state = FollowerAppState {
            binding_health: Default::default(),
            audit_writer: crate::runtime::test_support::audit_writer(&db).await,
            db_handles: aster_forge_db::DbHandles::single(db.clone()),
            driver_registry: Arc::new(
                crate::storage::DriverRegistry::noop()
                    .expect("built-in storage connector registry"),
            ),
            runtime_config,
            policy_snapshot: Arc::new(crate::storage::PolicySnapshot::new()),
            config: Arc::new(crate::config::Config::default()),
            cache,
            config_sync: aster_forge_config::ConfigSyncRuntime::disabled_for_test("aster_drive"),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
        };

        (state, db)
    }

    #[tokio::test]
    async fn follower_startup_audit_records_server_start() {
        let (state, db) = follower_state().await;

        record_server_start(&state).await;
        crate::services::ops::audit::flush(&state).await.unwrap();

        let count = aster_drive_model::entities::audit_log::Entity::find()
            .filter(
                aster_drive_model::entities::audit_log::Column::Action
                    .eq(aster_drive_model::types::AuditAction::ServerStart),
            )
            .count(&db)
            .await
            .expect("audit log query should succeed");
        assert_eq!(count, 1);
    }
}
