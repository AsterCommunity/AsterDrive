//! Publication receipt replay and corruption tests.

use chrono::Utc;
use sea_orm::sea_query::{Alias, Expr, ExprTrait as _, Query};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, Set,
};
use serde_json::Value;

use aster_drive_model::entities::{
    file, file_blob, folder, task_resource_publication, team, team_member, user,
};
use aster_drive_model::types::file_blob::FileBlobBacking;
use aster_drive_model::types::{TeamMemberRole, UserRole, UserStatus};
use aster_forge_db::transaction;

use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_forge_file_classification::FileCategory;

use super::{
    ArchiveCompressTestKind, ArchiveExtractTestKind, build_dispatch_test_state, enqueue_test_task,
    update_task,
};

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn publication_folder_snapshot() -> folder::Model {
    let now = Utc::now();
    folder::Model {
        id: 99,
        name: "published".into(),
        parent_id: None,
        team_id: None,
        owner_user_id: None,
        created_by_user_id: None,
        created_by_username: "fixture".into(),
        modified_by_user_id: None,
        modified_by_username: None,
        modified_at: None,
        policy_id: None,
        icon_kind: Default::default(),
        icon_value: None,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    }
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn reused_temp_file_receipts_refresh_scoped_quota_without_replaying_storage_writes() {
    use crate::db::repository::task_resource_publication_repo::TaskResourcePublication;
    use crate::services::events::storage_change::StorageChangeKind;
    use crate::services::workspace::storage;
    let state = build_dispatch_test_state().await;
    // Recovery receipt 是幂等写入证据，不能替代当前 actor/workspace 资格。
    // 使用真实用户、团队和成员关系，让本测试继续只验证重放与 quota event 语义。
    let now = Utc::now();
    user::ActiveModel {
        id: Set(11),
        username: Set("receipt-owner".into()),
        email: Set("receipt-owner@example.test".into()),
        password_hash: Set("not-used".into()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    team::ActiveModel {
        id: Set(42),
        name: Set("receipt-team".into()),
        description: Set(String::new()),
        created_by: Set(11),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    team_member::ActiveModel {
        team_id: Set(42),
        user_id: Set(11),
        role: Set(TeamMemberRole::Owner),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    for scope in [
        WorkspaceStorageScope::Personal { user_id: 11 },
        WorkspaceStorageScope::Team {
            team_id: 42,
            actor_user_id: 11,
        },
    ] {
        let task_id =
            enqueue_test_task::<ArchiveCompressTestKind>(&state, "receipt task", Value::Null).await;
        let file = file::Model {
            id: 99,
            name: "published.zip".into(),
            folder_id: None,
            team_id: match scope {
                WorkspaceStorageScope::Team { team_id, .. } => Some(team_id),
                _ => None,
            },
            blob_id: 1,
            size: 512,
            owner_user_id: Some(11),
            created_by_user_id: Some(11),
            created_by_username: "fixture".into(),
            modified_by_user_id: None,
            modified_by_username: None,
            modified_at: None,
            mime_type: "application/zip".into(),
            extension: "zip".into(),
            compound_extension: None,
            file_category: FileCategory::Archive,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };
        let receipt = TaskResourcePublication::for_task(task_id, "archive");
        receipt.insert_file(state.writer_db(), &file).await.unwrap();
        let mut events = state.storage_change_bus.subscribe();
        // Repeated recoveries may duplicate notifications; the silent variant must remain silent.
        for emit in [true, true, false] {
            let stored = storage::store_from_temp_internal(
                &state,
                storage::StoreFromTempParams::new(
                    scope,
                    None,
                    "ignored.zip",
                    "/missing/recovery-input",
                    512,
                ),
                storage::StoreFromTempHints {
                    task_publication: Some(receipt.clone()),
                    ..Default::default()
                },
                storage::NewFileMode::ResolveUnique,
                emit,
            )
            .await
            .unwrap();
            assert_eq!(stored, file);
            if emit {
                let event = events.try_recv().unwrap();
                assert_eq!(event.kind, StorageChangeKind::FileCreated);
                assert_eq!(event.file_ids, vec![file.id]);
                assert!(event.affects_quota);
                assert!(event.storage_delta.is_none());
                let payload = serde_json::to_value(event).unwrap();
                match scope {
                    WorkspaceStorageScope::Personal { .. } => {
                        assert_eq!(payload["workspace"]["kind"], "personal")
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        assert_eq!(payload["workspace"]["team_id"], team_id)
                    }
                }
            }
            assert!(events.try_recv().is_err());
            assert_eq!(
                file::Entity::find().count(state.writer_db()).await.unwrap(),
                0,
                "receipt replay must not create another file or read the missing temp input"
            );
        }
    }
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk query delete (`sea_orm::sea_query::Query::delete`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn task_publication_is_transactional_and_survives_owner_takeover() {
    use crate::db::repository::task_resource_publication_repo::TaskResourcePublication;
    let state = build_dispatch_test_state().await;
    let task_id =
        enqueue_test_task::<ArchiveExtractTestKind>(&state, "publication task", Value::Null).await;
    let db = state.writer_db();
    let publication = TaskResourcePublication::for_task(task_id, "directory:root");
    let snapshot = publication_folder_snapshot();
    let txn = transaction::begin_write(db).await.unwrap();
    publication.lock_owner_in(&txn).await.unwrap();
    publication.insert_folder(&txn, &snapshot).await.unwrap();
    txn.rollback().await.unwrap();
    assert!(publication.find_folder(db).await.unwrap().is_none());
    let txn = transaction::begin_write(db).await.unwrap();
    publication.lock_owner_in(&txn).await.unwrap();
    publication.insert_folder(&txn, &snapshot).await.unwrap();
    transaction::commit(txn).await.unwrap();
    update_task(&state, task_id, |query| {
        query.value(Alias::new("processing_token"), 1_i64);
    })
    .await;
    let successor = TaskResourcePublication::for_task(task_id, "directory:root");
    assert_eq!(
        successor.find_folder(db).await.unwrap(),
        Some(snapshot.clone())
    );
    assert!(
        successor.find_file(db).await.is_err(),
        "resource kind mismatch must not silently trigger a duplicate publication"
    );
    let deleted_folder = folder::ActiveModel {
        id: Set(snapshot.id),
        name: Set(snapshot.name.clone()),
        created_by_username: Set("fixture".to_string()),
        created_at: Set(snapshot.created_at),
        updated_at: Set(snapshot.updated_at),
        deleted_at: Set(Some(Utc::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    assert!(
        successor.find_folder(db).await.is_err(),
        "a soft-deleted live resource must not be restored from its publication snapshot"
    );
    let mut deleted_folder = deleted_folder.into_active_model();
    deleted_folder.deleted_at = Set(None);
    deleted_folder.update(db).await.unwrap();
    assert_eq!(
        successor.find_folder(db).await.unwrap(),
        Some(snapshot),
        "an active live resource should remain reusable"
    );
    let now = Utc::now();
    let mut policy = crate::storage::connectors::test_support::local_policy(
        std::env::temp_dir()
            .join(format!("task-publication-{}", task_id))
            .to_string_lossy()
            .into_owned(),
    );
    policy.name = "Task Publication Test Policy".to_string();
    let policy = crate::storage::connectors::test_support::insertable_policy(policy)
        .insert(db)
        .await
        .unwrap();
    let blob = file_blob::ActiveModel {
        hash: Set(format!("task-publication-{}", task_id)),
        size: Set(0),
        policy_id: Set(policy.id),
        storage_path: Set(Some(format!("task-publication-{}", task_id))),
        backing: Set(FileBlobBacking::Stored),
        ref_count: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let file = file::ActiveModel {
        name: Set("published.txt".to_string()),
        blob_id: Set(blob.id),
        size: Set(0),
        created_by_username: Set("fixture".to_string()),
        mime_type: Set("text/plain".to_string()),
        extension: Set("txt".to_string()),
        file_category: Set(FileCategory::Document),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(Some(now)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap();
    let file_receipt = TaskResourcePublication::for_task(task_id, "file:published.txt");
    file_receipt.insert_file(db, &file).await.unwrap();
    assert!(
        file_receipt.find_file(db).await.is_err(),
        "a soft-deleted file must not be restored from its publication snapshot"
    );
    file::Entity::delete_by_id(file.id).exec(db).await.unwrap();
    assert_eq!(
        file_receipt.find_file(db).await.unwrap(),
        Some(file),
        "a missing live row retains the snapshot replay contract"
    );
    let mut delete = Query::delete();
    delete
        .from_table(Alias::new("aster_forge_tasks"))
        .and_where(Expr::col(Alias::new("id")).eq(task_id));
    db.execute(&delete).await.unwrap();
    assert!(
        successor.find_folder(db).await.unwrap().is_none(),
        "task deletion must cascade its receipts"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
async fn corrupt_publication_is_an_error_instead_of_permission_to_repeat_a_side_effect() {
    use crate::db::repository::task_resource_publication_repo::TaskResourcePublication;
    let state = build_dispatch_test_state().await;
    let task_id = enqueue_test_task::<ArchiveExtractTestKind>(
        &state,
        "corrupt publication task",
        Value::Null,
    )
    .await;
    let publication = TaskResourcePublication::for_task(task_id, "directory:root");
    publication
        .insert_folder(state.writer_db(), &publication_folder_snapshot())
        .await
        .unwrap();
    for raw in [
        "not-json",
        r#"{"version":999,"resource":{"kind":"folder","value":{}}}"#,
    ] {
        task_resource_publication::Entity::update_many()
            .col_expr(
                task_resource_publication::Column::ResourceSnapshot,
                Expr::value(raw),
            )
            .filter(task_resource_publication::Column::TaskId.eq(task_id))
            .exec(state.writer_db())
            .await
            .unwrap();
        assert!(publication.find_folder(state.writer_db()).await.is_err());
    }
}
