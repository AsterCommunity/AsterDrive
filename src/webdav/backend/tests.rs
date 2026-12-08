//! Revalidation of the WebDAV root against HTTP conditions.


use super::*;
use aster_forge_db::DatabaseConfig;

async fn test_db() -> sea_orm::DatabaseConnection {
    crate::db::connection::open(
        &DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .expect("WebDAV backend test database should connect")
    .writer()
    .clone()
}

async fn revalidate_root_with_if_match(value: &'static str) -> Result<(), AsterDavMutationError> {
    let db = test_db().await;
    let path = DavPath::new("/").unwrap();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::IF_MATCH,
        http::HeaderValue::from_static(value),
    );
    let credentials =
        DavMutationCredentials::without_tokens(crate::services::files::lock::webdav_principal(1));
    let conditions = DavMutationConditions {
        credentials: &credentials,
        http_headers: &headers,
        http_method: aster_forge_webdav::DavMethod::Delete,
        http_target: &path,
    };

    let txn = aster_forge_db::transaction::begin(&db).await.unwrap();
    let result = revalidate_http_conditions(
        &txn,
        WorkspaceStorageScope::Personal { user_id: 1 },
        None,
        &path,
        &conditions,
    )
    .await;
    aster_forge_db::transaction::rollback(txn).await.unwrap();
    result
}

#[tokio::test]
async fn atomic_target_revalidation_rejects_mismatching_condition_on_root() {
    assert!(matches!(
        revalidate_root_with_if_match("\"missing-root-etag\"").await,
        Err(AsterDavMutationError::PreconditionFailed)
    ));
}

#[tokio::test]
async fn atomic_target_revalidation_accepts_if_match_star_on_root() {
    revalidate_root_with_if_match("*")
        .await
        .expect("If-Match star should match the existing WebDAV root");
}
