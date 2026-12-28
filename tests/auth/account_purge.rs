//! Account deletion step 1 closes access and queues Forge's account purge;
//! the purge drains content in batches and its effects follow each commit.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::common;

use actix_web::test;
use aster_drive::db::repository::{
    account_profile_repo, file_repo, folder_repo, policy_repo, revision_repo, share_repo,
    user_repo, webdav_account_repo,
};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::events::storage_change::{StorageChangeEvent, StorageChangeKind};
use aster_drive::services::user::account;
use aster_drive_model::entities::{file, file_blob, folder};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Set, Statement};
use serde_json::Value;

const PURGE_KIND: &str = "com.astercosm.forge.auth.account_purge";

async fn purged(state: &PrimaryAppState, account_id: i64) -> bool {
    let backend = state.writer_db().get_database_backend();
    let statement = Statement::from_string(
        backend,
        format!(
            "SELECT COUNT(*) FROM aster_forge_auth_accounts \
             WHERE id = {account_id} AND purged_at IS NOT NULL"
        ),
    );
    let row = state
        .writer_db()
        .query_one_raw(statement)
        .await
        .expect("purged query should succeed")
        .expect("count query returns one row");
    let count: i64 = row.try_get_by_index(0).expect("count column");
    count == 1
}

async fn profile_storage_used(state: &PrimaryAppState, account_id: i64) -> i64 {
    let backend = state.writer_db().get_database_backend();
    let row = state
        .writer_db()
        .query_one_raw(Statement::from_string(
            backend,
            format!("SELECT storage_used FROM account_profiles WHERE id = {account_id}"),
        ))
        .await
        .expect("storage used query should succeed")
        .expect("profile row should exist");
    row.try_get_by_index(0).expect("storage_used column")
}

async fn profile_count(state: &PrimaryAppState, account_id: i64) -> i64 {
    let backend = state.writer_db().get_database_backend();
    let row = state
        .writer_db()
        .query_one_raw(Statement::from_string(
            backend,
            format!("SELECT COUNT(*) FROM account_profiles WHERE id = {account_id}"),
        ))
        .await
        .expect("profile query should succeed")
        .expect("count query returns one row");
    row.try_get_by_index::<i64>(0).expect("count column")
}

fn drain_events(
    receiver: &mut tokio::sync::broadcast::Receiver<StorageChangeEvent>,
) -> Vec<StorageChangeEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture stamps a purge blob row with the current wall clock"
)]
async fn insert_purge_file(
    state: &PrimaryAppState,
    policy: &aster_drive_model::entities::storage_policy::Model,
    user_id: i64,
    index: usize,
) -> (i64, i64, String) {
    let db = state.writer_db();
    let now = Utc::now();
    let simple = uuid::Uuid::new_v4().simple().to_string();
    let path = format!("purge-test/{simple}");
    let blob = file_blob::ActiveModel {
        hash: Set(format!("{simple}{simple}")),
        size: Set(7),
        policy_id: Set(policy.id),
        storage_path: Set(Some(path.clone())),
        ref_count: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("purge blob should insert");
    let driver = state.driver_registry().get_driver(policy).unwrap();
    driver
        .put(&path, b"payload")
        .await
        .expect("purge object should be written");
    let file = file::ActiveModel {
        name: Set(format!("purge-file-{index}")),
        folder_id: Set(None),
        team_id: Set(None),
        blob_id: Set(blob.id),
        size: Set(7),
        owner_user_id: Set(Some(user_id)),
        created_by_user_id: Set(Some(user_id)),
        created_by_username: Set("purge-victim".to_string()),
        mime_type: Set("text/plain".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("purge file should insert");
    revision_repo::create_initial(db, &file, revision_repo::RevisionReason::Create)
        .await
        .expect("initial revision should exist");
    (file.id, blob.id, path)
}

#[actix_web::test]
async fn deletion_closes_access_and_queues_exactly_one_purge_before_content_removal() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "purge-victim",
        "purge-victim@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "purge-victim", "password123");
    let file_id = upload_test_file!(app, victim_token);

    let req = test::TestRequest::post()
        .uri("/api/v1/shares")
        .insert_header(("Cookie", common::access_cookie_header(&victim_token)))
        .insert_header(common::csrf_header_for(&victim_token))
        .set_json(serde_json::json!({ "target": { "type": "file", "id": file_id } }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let share_id = test::read_body_json::<Value, _>(resp).await["data"]["id"]
        .as_i64()
        .unwrap();
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&victim_token)))
        .insert_header(common::csrf_header_for(&victim_token))
        .set_json(serde_json::json!({
            "username": format!("purge-wd-{}", uuid::Uuid::new_v4().simple()),
            "password": format!("TEST_PASSWORD_{}", uuid::Uuid::new_v4().simple()),
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["id"].as_i64(), Some(victim_id));
    assert_eq!(body["data"]["username"], "purge-victim");
    assert!(body["data"]["deleted_at"].is_string());

    // The deletion transaction already closed access and queued the purge;
    // content removal is the queued task's work.
    assert!(
        user_repo::find_by_id(&db, state.account_store(), victim_id)
            .await
            .is_err()
    );
    assert!(share_repo::find_by_id(&db, share_id).await.is_err());
    assert!(
        webdav_account_repo::find_all_by_user(&db, victim_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(file_repo::find_by_id(&db, file_id).await.is_ok());
    assert_eq!(
        common::task_support::list_kind_name(&state, PURGE_KIND, 10)
            .await
            .len(),
        1,
        "deletion must queue exactly one purge task"
    );
    assert!(!purged(&state, victim_id).await);

    common::drain_tasks(&state).await;
    assert!(file_repo::find_by_id(&db, file_id).await.is_err());
    assert_eq!(profile_count(&state, victim_id).await, 0);
    assert!(purged(&state, victim_id).await);
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture stamps the purged folder row with the current wall clock while exercising Forge account purge batches"
)]
async fn purge_batches_advance_storage_usage_events_and_release_objects_after_commit() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let policy = policy_repo::find_default(&db)
        .await
        .unwrap()
        .expect("default policy");
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "batch-victim",
        "batch-victim@example.com",
        "password123"
    );
    let total = 101_i64 * 7;
    let mut files = Vec::new();
    for index in 0..101 {
        files.push(insert_purge_file(&state, &policy, victim_id, index).await);
    }
    let now = Utc::now();
    let folder = folder::ActiveModel {
        name: Set("purge-folder".to_string()),
        parent_id: Set(None),
        team_id: Set(None),
        owner_user_id: Set(Some(victim_id)),
        created_by_user_id: Set(Some(victim_id)),
        created_by_username: Set("batch-victim".to_string()),
        created_at: Set(now),
        updated_at: Set(now),
        deleted_at: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("purge folder should insert");
    account_profile_repo::set_storage_used(&db, victim_id, total)
        .await
        .unwrap();

    let mut events = state.storage_change_bus.subscribe();
    let deleted = account::force_delete(&state, victim_id).await.unwrap();
    assert_eq!(deleted.id, victim_id);
    assert!(file_repo::find_by_id(&db, files[0].0).await.is_ok());
    assert_eq!(
        common::task_support::list_kind_name(&state, PURGE_KIND, 10)
            .await
            .len(),
        1
    );

    // Fail the second file batch after its blob cleanup effect was recorded:
    // the first batch commits, the second rolls back leaving its object.
    common::install_failing_trigger(
        &db,
        "reject_purge_storage_update",
        "UPDATE",
        "account_profiles",
        &format!("OLD.id = {victim_id} AND NEW.storage_used = 0"),
    )
    .await;
    let first = common::drain_tasks(&state).await;
    assert!(
        first.failed > 0,
        "the second batch should fail the purge task"
    );
    let first_batch_events = drain_events(&mut events);
    assert_eq!(first_batch_events.len(), 1, "{first_batch_events:?}");
    assert_eq!(first_batch_events[0].kind, StorageChangeKind::FilePurged);
    assert_eq!(first_batch_events[0].file_ids.len(), 100);
    assert_eq!(first_batch_events[0].storage_delta, Some(-700));
    assert!(file_repo::find_blob_by_id(&db, files[0].1).await.is_err());
    let driver = state.driver_registry().get_driver(&policy).unwrap();
    assert!(!driver.exists(&files[0].2).await.unwrap());
    assert!(file_repo::find_by_id(&db, files[100].0).await.is_ok());
    assert!(file_repo::find_blob_by_id(&db, files[100].1).await.is_ok());
    assert!(
        driver.exists(&files[100].2).await.unwrap(),
        "rolled-back batch keeps its object"
    );
    assert_eq!(profile_storage_used(&state, victim_id).await, 7);
    assert!(!purged(&state, victim_id).await);

    let tasks = common::task_support::list_kind_name(&state, PURGE_KIND, 10).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].lifecycle().phase.status(),
        aster_forge_tasks::TaskStatus::Failed
    );
    common::drop_failing_trigger(&db, "reject_purge_storage_update", "account_profiles").await;

    let outcome = common::retry_task(&state, tasks[0].id()).await;
    assert!(matches!(
        outcome,
        aster_forge_tasks::RetryOutcome::Requeued(_)
    ));
    common::drain_tasks(&state).await;

    let remaining_events = drain_events(&mut events);
    assert_eq!(remaining_events.len(), 2, "{remaining_events:?}");
    assert_eq!(remaining_events[0].kind, StorageChangeKind::FilePurged);
    assert_eq!(remaining_events[0].file_ids, vec![files[100].0]);
    assert_eq!(remaining_events[0].storage_delta, Some(-7));
    assert_eq!(remaining_events[1].kind, StorageChangeKind::FolderPurged);
    assert_eq!(remaining_events[1].folder_ids, vec![folder.id]);
    assert!(file_repo::find_by_id(&db, files[100].0).await.is_err());
    assert!(file_repo::find_blob_by_id(&db, files[100].1).await.is_err());
    assert!(!driver.exists(&files[100].2).await.unwrap());
    assert!(folder_repo::find_by_id(&db, folder.id).await.is_err());
    assert_eq!(profile_count(&state, victim_id).await, 0);
    assert!(purged(&state, victim_id).await);
}

fn avatar_upload_payload() -> (String, Vec<u8>) {
    let boundary = "----AsterPurgeAvatarBoundary".to_string();
    let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        8,
        8,
        image::Rgba([255, 120, 0, 255]),
    ));
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"avatar.png\"\r\n\
             Content-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&png.into_inner());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

#[actix_web::test]
async fn avatar_objects_stay_when_the_last_batch_rolls_back_and_upkeep_finishes_the_purge() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let avatar_base_path = state
        .runtime_config()
        .get(aster_drive::config::avatar::AVATAR_DIR_KEY)
        .expect("avatar_dir should exist");
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "avatar-victim",
        "avatar-victim@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "avatar-victim", "password123");
    let (boundary, payload) = avatar_upload_payload();
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/profile/avatar/upload")
        .insert_header(("Cookie", common::access_cookie_header(&victim_token)))
        .insert_header(common::csrf_header_for(&victim_token))
        .insert_header((
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        ))
        .set_payload(payload)
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let avatar_user_dir =
        std::path::PathBuf::from(&avatar_base_path).join(format!("user/{victim_id}"));
    let avatar_v1_dir = avatar_user_dir.join("v1");
    assert!(avatar_v1_dir.exists());

    let delete_response = account::force_delete(&state, victim_id).await.unwrap();
    assert_eq!(delete_response.id, victim_id);
    common::install_failing_trigger(
        &db,
        "reject_mark_purged",
        "UPDATE",
        "aster_forge_auth_accounts",
        &format!("OLD.id = {victim_id} AND NEW.purged_at IS NOT NULL"),
    )
    .await;

    let stats = common::drain_tasks(&state).await;
    assert!(stats.failed > 0, "recording purged_at should fail");
    assert!(
        avatar_v1_dir.exists(),
        "rolled-back batch keeps avatar objects"
    );
    assert_eq!(profile_count(&state, victim_id).await, 1);
    assert!(!purged(&state, victim_id).await);
    let tasks = common::task_support::list_kind_name(&state, PURGE_KIND, 10).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].lifecycle().phase.status(),
        aster_forge_tasks::TaskStatus::Failed
    );

    common::drop_failing_trigger(&db, "reject_mark_purged", "aster_forge_auth_accounts").await;
    let settings = aster_forge_tasks::UpkeepSettings::new(
        state.runtime_config().values().clone(),
        &aster_drive::config::operations::MAINTENANCE_CLEANUP_INTERVAL_SECS,
    );
    let upkeep = state
        .account_kernel()
        .flows()
        .upkeep(state.account_kernel().sessions(), &settings);
    let outcome = (upkeep.run)().await;
    assert!(
        !matches!(
            outcome,
            aster_forge_tasks::ScheduledRunOutcome::Failed { .. }
        ),
        "upkeep should requeue the failed purge: {outcome:?}"
    );
    common::drain_tasks(&state).await;
    assert!(
        !avatar_user_dir.exists(),
        "upkeep's retry finishes the purge"
    );
    assert_eq!(profile_count(&state, victim_id).await, 0);
    assert!(purged(&state, victim_id).await);
}
