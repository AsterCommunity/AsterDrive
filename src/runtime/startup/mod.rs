//! 运行时子模块：`startup`。
mod common;
mod follower;
mod primary;

use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit;

pub use common::initialize_database_state;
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
    use aster_forge_audit::{AuditLogQuery, AuditLogSortKey, AuditLogStore, AuditLogOrder};
    use aster_forge_api::{PageLimit, SortOrder};
    use std::sync::Arc;

    async fn follower_state() -> crate::runtime::FollowerAppState {
        crate::runtime::test_support::primary_state().await.follower_view()
    }

    #[tokio::test]
    async fn follower_startup_audit_records_server_start() {
        let state = follower_state().await;
        state
            .audit_writer
            .start()
            .await
            .expect("test audit writer should start");

        record_server_start(&state).await;
        crate::services::ops::audit::flush(&state).await.unwrap();

        let page = state
            .audit_store
            .find_with_filters_cursor(AuditLogQuery {
                filter: aster_forge_audit::AuditLogFilter::default(),
                order: AuditLogOrder {
                    key: AuditLogSortKey::CreatedAt,
                    direction: SortOrder::Asc,
                },
                limit: PageLimit::new(10, 10),
                cursor: None,
            })
            .await
            .expect("audit query should succeed");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].action, "server_start");
    }
}
