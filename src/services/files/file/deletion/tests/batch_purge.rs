//! Batch purge reference aggregation tests.

use super::*;

#[tokio::test]
async fn batch_purge_aggregates_repeated_revision_blob_refs_and_logical_quota_once() {
    use crate::db::repository::revision_repo::{self, NewRevision, RevisionReason};
    let (state, user, policy, driver) = build_deletion_test_state().await;
    let db = state.writer_db();
    let mut files = Vec::new();
    let mut logical_bytes = 0;
    for index in 1..=16 {
        let size = index * 3;
        let path = format!("files/budget-{index}");
        let blob = create_blob(db, policy.id, &path, size, 3).await;
        driver.insert_object(&path);
        let file = create_file(db, user.id, blob.id, size, &format!("file-{index}")).await;
        for _ in 0..2 {
            let txn = aster_forge_db::transaction::begin_write(db).await.unwrap();
            revision_repo::append(
                &txn,
                file.id,
                None,
                NewRevision {
                    blob_id: blob.id,
                    logical_size: size,
                    mime_type: "application/octet-stream",
                    content_sha256: None,
                    creator_user_id: Some(user.id),
                    creator_display_name: "tester",
                    comment: None,
                    reason: RevisionReason::Overwrite,
                    created_at: test_now(),
                    etag: None,
                },
            )
            .await
            .unwrap();
            aster_forge_db::transaction::commit(txn).await.unwrap();
        }
        logical_bytes += size * 3;
        files.push(file);
    }
    set_user_storage_used(db, &user, logical_bytes).await;
    assert_eq!(
        batch_purge_in_scope(
            &state,
            WorkspaceStorageScope::Personal { user_id: user.id },
            files
        )
        .await
        .unwrap(),
        16
    );
    assert_eq!(driver.delete_calls(), 16);
    assert_eq!(
        crate::db::repository::account_profile_repo::find_by_id(db, user.id)
            .await
            .unwrap()
            .expect("user should remain")
            .storage_used,
        0
    );
    assert!(file_blob::Entity::find().all(db).await.unwrap().is_empty());
}
