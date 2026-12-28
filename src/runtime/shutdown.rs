//! Product shutdown audit behavior used by the Forge runtime graph.

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit;

/// 记录服务器关闭事件。
pub async fn record_server_shutdown<S: SharedRuntimeState>(state: &S) {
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
    use aster_forge_api::{PageLimit, SortOrder};
    use aster_forge_audit::{AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogSortKey};

    async fn follower_state() -> crate::runtime::FollowerAppState {
        crate::runtime::test_support::primary_state()
            .await
            .follower_view()
    }

    async fn audit_action_count(
        state: &crate::runtime::FollowerAppState,
        action: aster_drive_model::types::AuditAction,
    ) -> usize {
        let mut cursor = None;
        let mut count = 0;
        loop {
            let page = state
                .audit_store
                .find_with_filters_cursor(AuditLogQuery {
                    filter: AuditLogFilter {
                        action: Some(action.as_str()),
                        ..AuditLogFilter::default()
                    },
                    order: AuditLogOrder {
                        key: AuditLogSortKey::CreatedAt,
                        direction: SortOrder::Asc,
                    },
                    limit: PageLimit::new(200, 200),
                    cursor: cursor.as_ref(),
                })
                .await
                .expect("audit log query should succeed");
            count += page.items.len();
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        count
    }

    #[tokio::test]
    async fn follower_shutdown_audit_records_server_shutdown() {
        let state = follower_state().await;

        record_server_shutdown(&state).await;
        crate::services::ops::audit::flush(&state).await.unwrap();

        assert_eq!(
            audit_action_count(
                &state,
                aster_drive_model::types::AuditAction::ServerShutdown
            )
            .await,
            1
        );
    }
}
