use super::*;
use crate::config::DatabaseConfig;

async fn test_db() -> sea_orm::DatabaseConnection {
    crate::db::connect_with_metrics(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("WebDAV backend test database should connect")
}

async fn revalidate_root_with_if_match(value: &'static str) -> Result<(), AsterDavMutationError> {
    let db = test_db().await;
    let path = DavPath::new("/").unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::IF_MATCH,
        http::HeaderValue::from_static(value),
    );
    let _ = headers;
    let conditions = DavMutationConditions {
        submitted_tokens: &[],
        credentials: &DavMutationCredentials::without_tokens(DavPrincipal::Anonymous),
    };
    let txn = aster_forge_db::transaction::begin_write(&db)
        .await
        .expect("test transaction should begin");
    let result = revalidate_atomic_target(
        &txn,
        0,
        WorkspaceStorageScope::Personal { user_id: 1 },
        None,
        AtomicTargetRevalidation {
            path: &path,
            check_locks: false,
            deep: false,
        },
        &conditions,
        &aster_drive_migration::system_clock(),
    )
    .await;
    aster_forge_db::transaction::rollback(txn)
        .await
        .expect("test transaction should roll back");
    result
}

#[tokio::test]
async fn atomic_target_revalidation_without_locks_accepts_any_target() {
    revalidate_root_with_if_match("*")
        .await
        .expect("lock revalidation is a no-op without check_locks");
}

#[test]
fn atomic_lock_errors_keep_backend_kind_and_lock_limits() {
    assert!(matches!(
        map_atomic_lock_error(DavLockError::Backend(DavBackendError::new(
            DavBackendErrorKind::Forbidden,
        ))),
        AsterDavMutationError::FileSystem(error)
            if error.kind == DavBackendErrorKind::Forbidden
    ));
    assert!(matches!(
        map_atomic_lock_error(DavLockError::LimitExceeded),
        AsterDavMutationError::FileSystem(error)
            if error.kind == DavBackendErrorKind::StorageLimit
    ));
    assert!(matches!(
        map_atomic_lock_error(DavLockError::ParentMissing),
        AsterDavMutationError::Conflict
    ));
}
