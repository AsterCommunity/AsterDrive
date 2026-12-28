use super::*;
use crate::test_support::test_now;
use aster_forge_db::ExecuteSql as _;
use sea_orm::{ConnectOptions, Database, EntityTrait, QueryFilter};
use std::sync::Arc;
use tokio::sync::Barrier;

async fn activate_deltav_with_retry(
    db: &sea_orm::DatabaseConnection,
    file_id: i64,
) -> Result<file_revision_history::Model> {
    aster_forge_db::transaction::with_transaction_retrying(
        db,
        &aster_forge_db::retry::RetryConfig::deadlock(),
        move |attempt| {
            Box::pin(async move { activate_deltav(attempt.txn, file_id, test_now()).await })
        },
        |error: &AsterError| {
            error
                .database_error_kind()
                .is_some_and(aster_forge_db::DatabaseErrorKind::is_transient_locking)
        },
    )
    .await
}

#[tokio::test]
async fn concurrent_deltav_activation_preserves_one_root_and_timestamp() {
    let path = std::env::temp_dir().join(format!(
        "asterdrive-deltav-activation-{}.sqlite3",
        uuid::Uuid::new_v4().simple()
    ));
    let mut options = ConnectOptions::new(format!("sqlite://{}?mode=rwc", path.display()));
    options.max_connections(4).min_connections(1);
    let db = Database::connect(options).await.unwrap();
    db.execute_sql(
        "CREATE TABLE file_revision_histories (id INTEGER PRIMARY KEY, public_id TEXT NOT NULL, file_id INTEGER, current_revision_id INTEGER, next_sequence INTEGER NOT NULL, deltav_controlled_at TEXT, deltav_root_revision_id INTEGER, created_at TEXT NOT NULL, retired_at TEXT); \
         CREATE TABLE file_revisions (id INTEGER PRIMARY KEY, public_id TEXT NOT NULL, history_id INTEGER NOT NULL, sequence INTEGER NOT NULL, predecessor_revision_id INTEGER, blob_id INTEGER, logical_size INTEGER NOT NULL, mime_type TEXT, etag TEXT NOT NULL, content_sha256 TEXT, creator_user_id INTEGER, creator_display_name TEXT, comment TEXT, reason TEXT NOT NULL, created_at TEXT NOT NULL, retired_at TEXT, purged_at TEXT); \
         INSERT INTO file_revision_histories VALUES (1, 'history', 7, 2, 3, NULL, NULL, '2026-08-01T00:00:00Z', NULL); \
         INSERT INTO file_revisions VALUES (2, 'current', 1, 2, 1, 9, 5, 'text/plain', 'current-etag', NULL, NULL, NULL, NULL, 'overwrite', '2026-08-03T00:00:00Z', NULL, NULL);",
    )
    .await
    .unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let left_db = db.clone();
    let left_barrier = barrier.clone();
    let left = tokio::spawn(async move {
        left_barrier.wait().await;
        activate_deltav_with_retry(&left_db, 7).await
    });
    let right_db = db.clone();
    let right = tokio::spawn(async move {
        barrier.wait().await;
        activate_deltav_with_retry(&right_db, 7).await
    });
    let (left, right) = tokio::join!(left, right);
    let left = left.unwrap().unwrap();
    let right = right.unwrap().unwrap();

    assert_eq!(left.deltav_root_revision_id, Some(2));
    assert_eq!(right.deltav_root_revision_id, Some(2));
    assert_eq!(left.deltav_controlled_at, right.deltav_controlled_at);
    let final_history = find_history_by_file_id(&db, 7).await.unwrap();
    assert_eq!(final_history.deltav_root_revision_id, Some(2));
    assert_eq!(
        final_history.deltav_controlled_at,
        left.deltav_controlled_at
    );

    db.close().await.unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn retire_histories_preserves_existing_tombstone_timestamps() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_sql(
        "CREATE TABLE file_revision_histories (id INTEGER PRIMARY KEY, public_id TEXT NOT NULL, file_id INTEGER, current_revision_id INTEGER, next_sequence INTEGER NOT NULL, deltav_controlled_at TEXT, deltav_root_revision_id INTEGER, created_at TEXT NOT NULL, retired_at TEXT); \
         CREATE TABLE file_revisions (id INTEGER PRIMARY KEY, public_id TEXT NOT NULL, history_id INTEGER NOT NULL, sequence INTEGER NOT NULL, predecessor_revision_id INTEGER, blob_id INTEGER, logical_size INTEGER NOT NULL, mime_type TEXT, etag TEXT NOT NULL, content_sha256 TEXT, creator_user_id INTEGER, creator_display_name TEXT, comment TEXT, reason TEXT NOT NULL, created_at TEXT NOT NULL, retired_at TEXT, purged_at TEXT); \
         INSERT INTO file_revision_histories VALUES (1, 'history', 7, 2, 3, NULL, NULL, '2026-08-01T00:00:00Z', NULL); \
         INSERT INTO file_revisions VALUES (1, 'old', 1, 1, NULL, NULL, 5, NULL, 'old-etag', NULL, NULL, NULL, NULL, 'overwrite', '2026-08-01T00:00:00Z', '2026-08-02T00:00:00Z', '2026-08-02T00:00:00Z'); \
         INSERT INTO file_revisions VALUES (2, 'current', 1, 2, 1, 9, 5, 'text/plain', 'current-etag', NULL, NULL, NULL, NULL, 'overwrite', '2026-08-03T00:00:00Z', NULL, NULL);",
    )
    .await
    .unwrap();

    let old = FileRevision::find_by_id(1).one(&db).await.unwrap().unwrap();
    retire_histories(&db, &[7], test_now()).await.unwrap();
    let retired = FileRevision::find_by_id(1).one(&db).await.unwrap().unwrap();
    assert_eq!(retired.retired_at, old.retired_at);
    assert_eq!(retired.purged_at, old.purged_at);
    assert!(
        FileRevision::find()
            .filter(file_revision::Column::Id.eq(2))
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .retired_at
            .is_some()
    );
}
