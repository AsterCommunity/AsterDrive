//! 集成测试：`user_management`。

use crate::common;
use aster_forge_utils::time::{Clock as _, SystemClock};

use actix_web::test;
use sea_orm::EntityTrait;
use serde_json::Value;

fn avatar_upload_payload() -> (String, Vec<u8>) {
    let boundary = "----AsterAvatarBoundary".to_string();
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

// ── 策略删除保护：有 blob 引用则拒绝 ───────────────────────

#[actix_web::test]
async fn test_policy_delete_with_blobs_rejected() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    // 上传文件（会在默认策略创建 blob）
    let _file_id = upload_test_file!(app, token);

    // 获取策略 ID
    let req = test::TestRequest::get()
        .uri("/api/v1/admin/policies")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let policy_id = body["data"]["items"][0]["id"].as_i64().unwrap();

    // 尝试删除策略 → 应被拒绝（有 blob 引用）
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/policies/{policy_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "should reject policy delete with blobs, got {}",
        resp.status()
    );
}

// ── 用户强制删除：级联清理所有数据 ─────────────────────────

#[actix_web::test]
async fn test_force_delete_user() {
    let state = common::setup().await;
    let avatar_base_path = state
        .runtime_config
        .get(aster_drive::config::avatar::AVATAR_DIR_KEY)
        .expect("avatar_dir should exist");
    let app = create_test_app!(state);

    // 注册第一个用户（admin，id=1）
    let (admin_token, _) = register_and_login!(app);

    let victim_id = admin_create_user!(
        app,
        admin_token,
        "victim",
        "victim@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "victim", "password123");

    // 用第二个用户上传文件
    let _file_id = upload_test_file!(app, victim_token);

    // 用第二个用户上传头像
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
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let avatar_user_dir =
        std::path::PathBuf::from(&avatar_base_path).join(format!("user/{victim_id}"));
    let avatar_v1_dir = avatar_user_dir.join("v1");
    let avatar_512 = avatar_v1_dir.join("512.webp");
    let avatar_1024 = avatar_v1_dir.join("1024.webp");
    assert!(
        avatar_512.exists(),
        "avatar 512 should exist before force delete"
    );
    assert!(
        avatar_1024.exists(),
        "avatar 1024 should exist before force delete"
    );

    // 确认第二个用户可以在 admin 列表中看到
    let req = test::TestRequest::get()
        .uri("/api/v1/admin/users")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let users = body["data"]["items"].as_array().unwrap();
    assert!(users.iter().any(|u| u["id"].as_i64() == Some(victim_id)));

    // admin 强制删除第二个用户
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "force delete should succeed, got {}",
        resp.status()
    );

    // 确认用户不存在了
    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
    assert!(
        !avatar_512.exists(),
        "avatar 512 should be deleted during force delete"
    );
    assert!(
        !avatar_1024.exists(),
        "avatar 1024 should be deleted during force delete"
    );
    assert!(
        !avatar_v1_dir.exists(),
        "avatar version dir should be deleted during force delete"
    );
    assert!(
        !avatar_user_dir.exists(),
        "avatar user dir should be deleted during force delete"
    );
}

#[actix_web::test]
async fn test_force_delete_user_preserves_team_upload_and_blob_ref() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let config_store = state.forge_stores.system_config.clone();
    let runtime_config = state.runtime_config.clone();
    let app = create_test_app!(state);

    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "team-uploader",
        "team-uploader@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "team-uploader", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/teams")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "name": "Force Delete Provenance" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let team_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/members"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "user_id": victim_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let (status, body) = common::upload_via_server_session(
        &app,
        &victim_token,
        &format!("/api/v1/teams/{team_id}/files"),
        "team-owned.txt",
        "text/plain",
        b"still team data",
    )
    .await;
    assert_eq!(status, 201);
    let file_id = body["data"]["id"].as_i64().unwrap();

    let before_file = aster_drive::db::repository::file_repo::find_by_id(&db, file_id)
        .await
        .unwrap();
    assert_eq!(before_file.team_id, Some(team_id));
    assert_eq!(before_file.owner_user_id, None);
    assert_eq!(before_file.created_by_user_id, Some(victim_id));
    assert_eq!(before_file.created_by_username, "team-uploader");
    let blob_id = before_file.blob_id;
    let before_blob = aster_drive::db::repository::file_repo::find_blob_by_id(&db, blob_id)
        .await
        .unwrap();
    let before_ref_count = before_blob.ref_count;

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    assert!(
        aster_drive::db::repository::user_repo::find_by_id(&db, victim_id)
            .await
            .is_err()
    );

    let after_file = aster_drive::db::repository::file_repo::find_by_id(&db, file_id)
        .await
        .unwrap();
    assert_eq!(after_file.team_id, Some(team_id));
    assert_eq!(after_file.owner_user_id, None);
    assert_eq!(after_file.created_by_user_id, None);
    assert_eq!(after_file.created_by_username, "team-uploader");

    let after_blob = aster_drive::db::repository::file_repo::find_blob_by_id(&db, blob_id)
        .await
        .unwrap();
    assert_eq!(after_blob.ref_count, before_ref_count);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/files/{file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["owner_user_id"], Value::Null);
    assert_eq!(body["data"]["created_by_user_id"], Value::Null);
    assert_eq!(body["data"]["created_by_username"], "team-uploader");

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/files/{file_id}/download"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body = test::read_body(resp).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(&body[..], b"still team data");

    let team_members = aster_drive_model::entities::team_member::Entity::find()
        .all(&db)
        .await
        .unwrap();
    assert!(
        team_members
            .iter()
            .all(|member| member.user_id != victim_id)
    );

    let mut max_versions = config_store
        .find("max_versions_per_file")
        .await
        .unwrap()
        .unwrap();
    max_versions.value = "1".to_string();
    runtime_config.apply(max_versions);

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/teams/{team_id}/files/{file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload("team update one")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/teams/{team_id}/files/{file_id}/content"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .insert_header(("Content-Type", "application/octet-stream"))
        .set_payload("team update two")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let after_update_file = aster_drive::db::repository::file_repo::find_by_id(&db, file_id)
        .await
        .unwrap();
    assert_eq!(after_update_file.created_by_user_id, None);
    assert_eq!(after_update_file.created_by_username, "team-uploader");

    let history = aster_drive::db::repository::revision_repo::find_history_by_file_id(&db, file_id)
        .await
        .unwrap();
    let revisions = aster_drive::db::repository::revision_repo::find_by_file_id(&db, file_id)
        .await
        .unwrap();
    assert_eq!(revisions.len(), 2);
    let historical = revisions
        .iter()
        .find(|revision| Some(revision.id) != history.current_revision_id)
        .unwrap();
    assert_eq!(historical.logical_size, "team update one".len() as i64);

    let after_update_storage = aster_drive::db::repository::team_repo::find_by_id(&db, team_id)
        .await
        .unwrap()
        .storage_used;
    assert_eq!(
        after_update_storage,
        "team update one".len() as i64 + "team update two".len() as i64
    );
}

#[actix_web::test]
async fn test_force_delete_user_with_gravatar_profile() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let victim_id = admin_create_user!(
        app,
        admin_token,
        "gravatar-victim",
        "gravatar-victim@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "gravatar-victim", "password123");

    let req = test::TestRequest::put()
        .uri("/api/v1/auth/profile/avatar/source")
        .insert_header(("Cookie", common::access_cookie_header(&victim_token)))
        .insert_header(common::csrf_header_for(&victim_token))
        .set_json(serde_json::json!({
            "source": "gravatar"
        }))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_force_delete_user_tolerates_missing_avatar_object() {
    let state = common::setup().await;
    let avatar_base_path = state
        .runtime_config
        .get(aster_drive::config::avatar::AVATAR_DIR_KEY)
        .expect("avatar_dir should exist");
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let victim_id = admin_create_user!(
        app,
        admin_token,
        "missavatar",
        "missavatar@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "missavatar", "password123");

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
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let avatar_user_dir =
        std::path::PathBuf::from(&avatar_base_path).join(format!("user/{victim_id}"));
    let avatar_v1_dir = avatar_user_dir.join("v1");
    let avatar_512 = avatar_v1_dir.join("512.webp");
    let avatar_1024 = avatar_v1_dir.join("1024.webp");
    assert!(avatar_512.exists());
    assert!(avatar_1024.exists());

    std::fs::remove_file(&avatar_512).unwrap();
    assert!(!avatar_512.exists());
    assert!(avatar_1024.exists());

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(!avatar_1024.exists());
    assert!(!avatar_v1_dir.exists());
    assert!(!avatar_user_dir.exists());
}

// ── 不能删除初始管理员 id=1 ────────────────────────────────

#[actix_web::test]
async fn test_admin_create_user_uses_default_quota_and_policy() {
    use aster_drive::db::repository::policy_group_repo;

    let state = common::setup().await;
    let expected_default_id = policy_group_repo::find_default_group(state.writer_db())
        .await
        .unwrap()
        .expect("default policy group should exist")
        .id;
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::put()
        .uri("/api/v1/admin/config/default_storage_quota")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "value": "1048576" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/users")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "quotauser",
            "email": "quotauser@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let user = &body["data"]["user"];
    let user_id = user["id"].as_i64().unwrap();
    assert_eq!(user["storage_quota"], 1_048_576);
    assert!(user_id > 0);
    assert_eq!(
        user["policy_group_id"].as_i64().unwrap(),
        expected_default_id
    );
}

#[actix_web::test]
async fn test_cannot_delete_initial_admin() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    // 尝试删除 id=1
    let req = test::TestRequest::delete()
        .uri("/api/v1/admin/users/1")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "should reject deleting initial admin, got {}",
        resp.status()
    );
}

// ── 不能删除 admin 角色用户 ────────────────────────────────

#[actix_web::test]
async fn test_cannot_delete_admin_role() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    // 注册第二个用户
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "admin2",
            "email": "admin2@example.com",
            "password": "password123"
        }))
        .to_request();
    let _: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;

    // 获取 admin2 的 ID
    let req = test::TestRequest::get()
        .uri("/api/v1/admin/users")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let users = body["data"]["items"].as_array().unwrap();
    let admin2_id = users.iter().find(|u| u["username"] == "admin2").unwrap()["id"]
        .as_i64()
        .unwrap();

    // 提升为 admin
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{admin2_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({"role": "admin"}))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // 尝试删除 admin2 → 应被拒绝
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{admin2_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp: actix_web::dev::ServiceResponse = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "should reject deleting admin role user, got {}",
        resp.status()
    );
}

/// A registration that loses a concurrent race for its username still identifies the colliding
/// field internally, and the response does not reveal it. The pre-check cannot see the
/// uncommitted winner, so the conflict surfaces at INSERT inside the registration transaction.
/// The insert's untargeted `ON CONFLICT` reports the collision without aborting that
/// transaction, so the follow-up lookup still runs on every backend; external sign-up relies
/// on the precise code to retry with another username.
#[actix_web::test]
async fn concurrent_registration_rejects_the_duplicate_as_an_account_conflict() {
    use aster_drive::db::repository::user_repo;
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{UserRole, UserStatus};
    use sea_orm::Set;

    // The winner, the registration and the lock-wait probe each need a connection.
    let state = common::setup_with_pool_size(4).await;
    common::create_test_account(&state, "raceadmin", "raceadmin@test.com", "password123")
        .await
        .unwrap();

    let winner = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let now = SystemClock.now();
    user_repo::create(
        &winner,
        user::ActiveModel {
            username: Set("racer".to_string()),
            email: Set("racer-winner@test.com".to_string()),
            password_hash: Set("x".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            must_change_password: Set(false),
            session_version: Set(1),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let (contender_state, session) = common::contender(&state).await;
    let mut loser = tokio::spawn(async move {
        aster_drive::services::auth::local::register(
            &contender_state,
            "racer",
            "racer-loser@test.com",
            "password123",
        )
        .await
    });
    // Commit only once the registration passed its pre-check and is blocked on the unique index,
    // so the conflict surfaces at INSERT.
    common::wait_for_lock_waiter(
        &state,
        session,
        &mut loser,
        "the registration waits on the uncommitted username",
    )
    .await;
    aster_forge_db::transaction::commit(winner).await.unwrap();
    let loser = loser.await.expect("the registration task");

    let error = loser.expect_err("the second registration of a username must fail");
    use aster_drive::api::api_error_code::ApiErrorCode;
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::AuthUsernameExists,
        "{error:?}"
    );
    assert_eq!(
        error.client_api_error_code(),
        ApiErrorCode::AuthIdentifierExists,
        "{error:?}"
    );
}

/// A password reset request that races another request for the same account reports the
/// cooldown outcome, not a database error, and does not replace the winner's token. Both
/// requests lock the user row before deciding the cooldown, so the loser waits for the winner
/// to commit and then sees its token on every backend. Before #790, MySQL's locking DELETE
/// replaced the winner's token and queued a second mail.
#[actix_web::test]
async fn concurrent_password_reset_request_reports_the_active_request() {
    use aster_drive_model::entities::contact_verification_token;
    use aster_drive_model::types::{VerificationChannel, VerificationPurpose};
    use sea_orm::{ActiveModelTrait, Set};

    let state = common::setup_with_pool_size(4).await;
    let account =
        common::create_test_account(&state, "resetracer", "resetracer@test.com", "password123")
            .await
            .unwrap();

    let winner = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    // A real request locks the user row before deciding the cooldown and issuing the token.
    aster_drive::db::repository::user_repo::lock_by_id(&winner, account.id)
        .await
        .unwrap();
    let now = SystemClock.now();
    contact_verification_token::ActiveModel {
        user_id: Set(account.id),
        channel: Set(VerificationChannel::Email),
        purpose: Set(VerificationPurpose::PasswordReset),
        target: Set("resetracer@test.com".to_string()),
        token_hash: Set("winner-token-hash".to_string()),
        expires_at: Set(now + chrono::Duration::hours(1)),
        consumed_at: Set(None),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&winner)
    .await
    .unwrap();

    let (contender_state, session) = common::contender(&state).await;
    let mut loser = tokio::spawn(async move {
        aster_drive::services::auth::local::request_password_reset(
            &contender_state,
            "resetracer@test.com",
        )
        .await
    });
    common::wait_for_lock_waiter(
        &state,
        session,
        &mut loser,
        "the reset request waits on the locked user row",
    )
    .await;
    aster_forge_db::transaction::commit(winner).await.unwrap();
    let loser = loser.await.expect("the reset request task");

    let result = loser.expect("a concurrent active request is the cooldown outcome, not an error");
    // The account identity is what the audit log records.
    assert_eq!(result.user.map(|user| user.id), Some(account.id));

    // The winner's token stays the only active one and the loser queued no reset mail: the
    // loser decided the cooldown on the locked user row after the winner committed (#790).
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let tokens = contact_verification_token::Entity::find()
        .filter(contact_verification_token::Column::UserId.eq(account.id))
        .filter(contact_verification_token::Column::Purpose.eq(VerificationPurpose::PasswordReset))
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(tokens.len(), 1, "{tokens:?}");
    assert_eq!(tokens[0].token_hash, "winner-token-hash");
    assert!(tokens[0].consumed_at.is_none(), "{tokens:?}");
    let queued_mail = state.forge_stores.mail_outbox.count_active().await.unwrap();
    assert_eq!(queued_mail, 0);
}

#[actix_web::test]
async fn test_force_delete_failure_at_last_statement_keeps_the_account_intact() {
    use aster_drive::db::repository::{
        file_repo, folder_repo, share_repo, user_repo, webdav_account_repo,
    };

    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "atomic-victim",
        "atomic-victim@example.com",
        "password123"
    );
    let (victim_token, _) = login_user!(app, "atomic-victim", "password123");
    let file_id = upload_test_file!(app, victim_token);
    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&victim_token)))
        .insert_header(common::csrf_header_for(&victim_token))
        .set_json(serde_json::json!({ "name": "kept" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let folder_id = test::read_body_json::<Value, _>(resp).await["data"]["id"]
        .as_i64()
        .unwrap();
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
            "username": format!("atomic-{}", uuid::Uuid::new_v4().simple()),
            "password": format!("TEST_PASSWORD_{}", uuid::Uuid::new_v4().simple()),
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let blob_id = file_repo::find_by_id(&db, file_id).await.unwrap().blob_id;
    let blob = file_repo::find_blob_by_id(&db, blob_id).await.unwrap();

    // The user row is the force-delete transaction's last statement.
    common::install_failing_trigger(
        &db,
        "reject_force_delete",
        "DELETE",
        "users",
        &format!("OLD.id = {victim_id}"),
    )
    .await;
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(
        resp.status().is_server_error(),
        "an injected failure must fail the deletion, got {}",
        resp.status()
    );

    // Nothing of the account was deleted, and no object was removed.
    user_repo::find_by_id(&db, victim_id)
        .await
        .expect("user must survive the failed deletion");
    assert!(file_repo::find_by_id(&db, file_id).await.is_ok());
    assert!(folder_repo::find_by_id(&db, folder_id).await.is_ok());
    assert!(share_repo::find_by_id(&db, share_id).await.is_ok());
    assert_eq!(
        webdav_account_repo::find_all_by_user(&db, victim_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let kept_blob = file_repo::find_blob_by_id(&db, blob_id).await.unwrap();
    assert_eq!(kept_blob.ref_count, blob.ref_count);
    let policy = state
        .policy_snapshot
        .get_policy(blob.policy_id)
        .expect("blob policy should be loaded");
    let driver = state.driver_registry.get_driver(&policy).unwrap();
    assert!(
        driver
            .exists(blob.storage_path.as_deref().unwrap())
            .await
            .unwrap(),
        "the blob object must survive the failed deletion"
    );

    common::drop_failing_trigger(&db, "reject_force_delete", "users").await;
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{victim_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert!(user_repo::find_by_id(&db, victim_id).await.is_err());
    assert!(file_repo::find_by_id(&db, file_id).await.is_err());
    assert!(file_repo::find_blob_by_id(&db, blob_id).await.is_err());
    assert!(
        !driver
            .exists(blob.storage_path.as_deref().unwrap())
            .await
            .unwrap()
    );
}

/// #795 review: force-delete decides each upload session's remote cleanup
/// from the rows it lists, so a listed session must not complete (or vanish)
/// before the deletion commits. The listing holds row locks on PostgreSQL and
/// MySQL; SQLite serializes writers and has nothing to check.
#[actix_web::test]
async fn test_force_delete_upload_session_listing_blocks_concurrent_completion() {
    use aster_drive::db::repository::{policy_repo, upload_session_repo};
    use aster_drive_model::entities::upload_session;
    use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus};
    use sea_orm::{ColumnTrait, QueryFilter, Set, TransactionTrait};

    let state = common::setup_with_pool_size(2).await;
    let db = state.writer_db().clone();
    if !aster_forge_db::lock::supports_row_locks(db.get_database_backend()) {
        return;
    }
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let victim_id = admin_create_user!(
        app,
        admin_token,
        "locked-sessions",
        "locked-sessions@example.com",
        "password123"
    );
    let policy = policy_repo::find_default(&db).await.unwrap().unwrap();
    let now = SystemClock.now();
    let session_id = uuid::Uuid::new_v4().to_string();
    upload_session_repo::create(
        &db,
        upload_session::ActiveModel {
            id: Set(session_id.clone()),
            user_id: Set(victim_id),
            team_id: Set(None),
            frontend_client_id: Set(None),
            filename: Set("in-flight.bin".to_string()),
            mime_type: Set("application/octet-stream".to_string()),
            total_size: Set(10),
            chunk_size: Set(5),
            total_chunks: Set(2),
            received_count: Set(2),
            folder_id: Set(None),
            policy_id: Set(policy.id),
            placement_profile_id: Set(1),
            placement_rule_id: Set(None),
            placement_revision: Set(1),
            placement_execution_preference: Set("automatic".to_string()),
            status: Set(UploadSessionStatus::Assembling),
            session_kind: Set(UploadSessionKind::OffsetStaging),
            object_temp_key: Set(None),
            object_multipart_id: Set(None),
            provider_session_ciphertext: Set(None),
            file_id: Set(None),
            created_at: Set(now),
            expires_at: Set(now + chrono::Duration::hours(1)),
            updated_at: Set(now),
        },
    )
    .await
    .unwrap();

    #[expect(
        clippy::disallowed_methods,
        reason = "holds the force-delete listing open while a competitor tries to complete"
    )]
    let deletion = db.begin().await.unwrap();
    let listed = upload_session_repo::lock_all_by_user(&deletion, victim_id)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, UploadSessionStatus::Assembling);

    let completion = upload_session::Entity::update_many()
        .col_expr(
            upload_session::Column::Status,
            sea_orm::sea_query::Expr::value(UploadSessionStatus::Completed),
        )
        .filter(upload_session::Column::Id.eq(session_id.as_str()))
        .exec(&db);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), completion)
            .await
            .is_err(),
        "a listed session must not complete while the deletion is open"
    );
    aster_forge_db::transaction::rollback(deletion)
        .await
        .unwrap();
}

#[actix_web::test]
async fn setup_registration_and_admin_creation_give_each_account_its_own_public_id() {
    use aster_drive::services::auth::local::{create_user_by_admin, register, setup};

    let state = common::setup().await;
    setup(&state, "idadmin", "idadmin@example.com", "password123")
        .await
        .expect("setup should create the first account");
    register(&state, "idmember", "idmember@example.com", "password123")
        .await
        .expect("registration should create an account");
    for name in ["idcreated1", "idcreated2"] {
        create_user_by_admin(
            &state,
            name,
            &format!("{name}@example.com"),
            "password123",
            false,
        )
        .await
        .expect("an administrator should create the account");
    }

    common::accounts::assert_distinct_public_ids(state.writer_db(), 4).await;
}

#[actix_web::test]
async fn an_account_insert_without_a_public_id_is_refused() {
    use aster_drive_model::entities::user;
    use aster_drive_model::types::{UserRole, UserStatus};
    use sea_orm::Set;

    // `Entity::insert` skips `ActiveModelBehavior::before_save`, so nothing generates the id:
    // the schema must refuse the row (NOT NULL, and a trigger on SQLite's empty default).
    let state = common::setup().await;
    let now = SystemClock.now();
    let refused = user::Entity::insert(user::ActiveModel {
        username: Set("noid".to_string()),
        email: Set("noid@example.com".to_string()),
        password_hash: Set("x".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        must_change_password: Set(false),
        session_version: Set(1),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    })
    .exec(state.writer_db())
    .await;

    assert!(
        refused.is_err(),
        "an account without a public id was stored"
    );
}
