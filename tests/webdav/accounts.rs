//! WebDAV 账号管理测试

use crate::common;

use actix_web::{App, test, web};
use aster_drive::config::{RateLimitConfig, RateLimitTier};
use aster_drive::db::repository::webdav_account_repo;
use aster_drive_model::entities::{audit_log, team, team_member, user, webdav_account};
use aster_drive_model::types::{AuditAction, TeamMemberRole, UserRole, UserStatus};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};
use serde_json::Value;
use std::num::{NonZeroU32, NonZeroU64};

fn webdav_test_password(label: &str) -> String {
    format!("TEST_PASSWORD_{label}")
}

async fn seed_team_for_webdav_account_test(
    state: &aster_drive::runtime::PrimaryAppState,
    user_id: i64,
) -> i64 {
    let now = Utc::now();
    let default_policy_group =
        aster_drive::db::repository::policy_group_repo::find_default_group(state.writer_db())
            .await
            .expect("default policy group lookup should succeed")
            .expect("default policy group should exist");
    let team = team::ActiveModel {
        name: Set("WebDAV Account Team".to_string()),
        description: Set("Team WebDAV account management".to_string()),
        created_by: Set(user_id),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(Some(default_policy_group.id)),
        created_at: Set(now),
        updated_at: Set(now),
        archived_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("team should be inserted");
    team_member::ActiveModel {
        team_id: Set(team.id),
        user_id: Set(user_id),
        role: Set(TeamMemberRole::Owner),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("team owner membership should be inserted");
    team.id
}

async fn add_team_member_for_webdav_account_test(
    state: &aster_drive::runtime::PrimaryAppState,
    team_id: i64,
    user_id: i64,
    role: TeamMemberRole,
) {
    let now = Utc::now();
    team_member::ActiveModel {
        team_id: Set(team_id),
        user_id: Set(user_id),
        role: Set(role),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("team membership should be inserted");
}

async fn seed_active_user_for_webdav_account_test(
    state: &aster_drive::runtime::PrimaryAppState,
    username: &str,
) -> user::Model {
    let now = Utc::now();
    user::ActiveModel {
        username: Set(username.to_string()),
        email: Set(format!("{username}@example.com")),
        password_hash: Set(aster_forge_crypto::hash_password("password123")
            .expect("test user password should hash")),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        session_version: Set(0),
        email_verified_at: Set(Some(now)),
        pending_email: Set(None),
        storage_used: Set(0),
        storage_quota: Set(0),
        policy_group_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        config: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("active user should be inserted")
}

async fn webdav_audit_action_count(
    state: &aster_drive::runtime::PrimaryAppState,
    action: AuditAction,
) -> u64 {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
    audit_log::Entity::find()
        .filter(audit_log::Column::Action.eq(action))
        .count(state.writer_db())
        .await
        .expect("audit log query should succeed")
}

async fn latest_webdav_audit_details(
    state: &aster_drive::runtime::PrimaryAppState,
    action: AuditAction,
) -> Value {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
    let row = audit_log::Entity::find()
        .filter(audit_log::Column::Action.eq(action))
        .order_by_desc(audit_log::Column::Id)
        .one(state.writer_db())
        .await
        .expect("audit log query should succeed")
        .expect("expected at least one audit log row");
    serde_json::from_str(
        row.details
            .as_deref()
            .expect("audit row should carry details JSON"),
    )
    .expect("audit details should parse as JSON")
}

#[actix_web::test]
async fn test_legacy_webdav_password_rehashes_and_stale_cas_cannot_overwrite_it() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_policy(&mut state, 16).await;
    let user = common::create_test_account(
        &state,
        "davowner",
        "legacy-webdav-owner@example.com",
        "owner-password",
    )
    .await
    .unwrap();
    let created = aster_drive::services::webdav::account::create(
        &state,
        user.id,
        "legacy-webdav-account",
        Some("legacy-webdav-password"),
        None,
        aster_drive_model::types::WebdavAccessMode::ReadWrite,
    )
    .await
    .unwrap();
    let legacy_hash = aster_forge_crypto::hash_password_with_policy(
        "legacy-webdav-password",
        &common::test_password_hash_policy(8),
    )
    .unwrap();
    let account = webdav_account_repo::find_by_id(state.writer_db(), created.id)
        .await
        .unwrap();
    let mut active = account.into_active_model();
    active.password_hash = Set(legacy_hash.clone());
    webdav_account_repo::update(state.writer_db(), active)
        .await
        .unwrap();

    assert!(
        aster_drive::services::webdav::account::test_credentials(
            &state,
            user.id,
            "legacy-webdav-account",
            "wrong-password",
        )
        .await
        .is_err()
    );
    assert_eq!(
        webdav_account_repo::find_by_id(state.writer_db(), created.id)
            .await
            .unwrap()
            .password_hash,
        legacy_hash
    );

    aster_drive::services::webdav::account::test_credentials(
        &state,
        user.id,
        "legacy-webdav-account",
        "legacy-webdav-password",
    )
    .await
    .unwrap();
    let upgraded = webdav_account_repo::find_by_id(state.writer_db(), created.id)
        .await
        .unwrap();
    assert!(
        upgraded
            .password_hash
            .starts_with("$argon2id$v=19$m=16,t=1,p=1$")
    );

    assert!(
        !webdav_account_repo::update_password_hash_if_current(
            state.writer_db(),
            created.id,
            &legacy_hash,
            "must-not-overwrite-current-hash",
        )
        .await
        .unwrap()
    );
    assert_eq!(
        webdav_account_repo::find_by_id(state.writer_db(), created.id)
            .await
            .unwrap()
            .password_hash,
        upgraded.password_hash
    );
}

#[actix_web::test]
async fn test_webdav_account_crud() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    // 创建 WebDAV 账号
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "webdav_user",
            "password": webdav_test_password("PERSONAL_CRUD")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 201, "personal account create failed: {body}");
    assert_eq!(body["data"]["username"], "webdav_user");
    let account_id = body["data"]["id"].as_i64().unwrap();
    assert_eq!(
        webdav_audit_action_count(&state, AuditAction::WebdavAccountCreate).await,
        1
    );
    assert_eq!(
        webdav_audit_action_count(&state, AuditAction::TeamWebdavAccountCreate).await,
        0
    );

    // 分页列出账号
    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts?limit=1&offset=0")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["limit"], 1);
    assert_eq!(body["data"]["offset"], 0);
    assert_eq!(body["data"]["items"].as_array().unwrap().len(), 1);

    // 禁用账号
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/toggle"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], false);

    // 再次 toggle 启用
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/toggle"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], true);

    // 删除账号
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // 列表应为空
    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["items"].as_array().unwrap().len(), 0);
    assert_eq!(body["data"]["total"], 0);
}

#[actix_web::test]
async fn test_team_webdav_account_crud_is_separate_from_personal_accounts() {
    let state = common::setup().await;
    let team_state = state.clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let me_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let me_resp = test::call_service(&app, me_req).await;
    assert_eq!(me_resp.status(), 200);
    let me_body: Value = test::read_body_json(me_resp).await;
    let user_id = me_body["data"]["id"].as_i64().unwrap();
    let team_id = seed_team_for_webdav_account_test(&team_state, user_id).await;

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
                "username": "team_webdav_user",
                "password": webdav_test_password("TEAM_CRUD")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["username"], "team_webdav_user");
    assert_eq!(body["data"]["team_id"], team_id);
    let account_id = body["data"]["id"].as_i64().unwrap();
    assert_eq!(
        webdav_audit_action_count(&team_state, AuditAction::TeamWebdavAccountCreate).await,
        1
    );
    assert_eq!(
        webdav_audit_action_count(&team_state, AuditAction::WebdavAccountCreate).await,
        0
    );

    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["total"], 0,
        "personal account list must not include team WebDAV accounts"
    );

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["team_id"], team_id);

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{account_id}/toggle"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], false);
    assert_eq!(body["data"]["team_id"], team_id);
    assert_eq!(
        webdav_audit_action_count(&team_state, AuditAction::TeamWebdavAccountToggle).await,
        1
    );

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        webdav_audit_action_count(&team_state, AuditAction::TeamWebdavAccountDelete).await,
        1
    );

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["total"], 0);
}

#[actix_web::test]
async fn test_team_webdav_account_visibility_and_management_boundaries() {
    let state = common::setup().await;
    let team_state = state.clone();
    let app = create_test_app!(state);
    let (owner_token, _) = register_and_login!(app);

    let me_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let me_resp = test::call_service(&app, me_req).await;
    assert_eq!(me_resp.status(), 200);
    let me_body: Value = test::read_body_json(me_resp).await;
    let owner_id = me_body["data"]["id"].as_i64().unwrap();
    let team_id = seed_team_for_webdav_account_test(&team_state, owner_id).await;

    let member = seed_active_user_for_webdav_account_test(&team_state, "team-webdav-member").await;
    add_team_member_for_webdav_account_test(
        &team_state,
        team_id,
        member.id,
        TeamMemberRole::Member,
    )
    .await;
    let (member_token, _) = login_user!(app, "team-webdav-member", "password123");

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "username": "owner_team_webdav",
            "password": webdav_test_password("OWNER")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let owner_account_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .set_json(serde_json::json!({
            "username": "member_team_webdav",
            "password": webdav_test_password("MEMBER")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        201,
        "plain team members should create their own team WebDAV accounts"
    );
    let body: Value = test::read_body_json(resp).await;
    let member_account_id = body["data"]["id"].as_i64().unwrap();
    assert!(body["data"].get("user_id").is_none());

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let member_items = body["data"]["items"].as_array().unwrap();
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(member_items[0]["id"], member_account_id);
    assert_eq!(member_items[0]["user_id"], member.id);

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["total"], 2,
        "team owners/admins should see all team WebDAV accounts"
    );

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{owner_account_id}/toggle"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "plain team members must not toggle another member's team WebDAV account"
    );

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{member_account_id}/toggle"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], false);

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{owner_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        403,
        "plain team members must not delete another member's team WebDAV account"
    );

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{member_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{owner_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn test_team_webdav_accounts_are_deleted_when_archived_team_is_purged() {
    let state = common::setup().await;
    let now = Utc::now();
    let owner = seed_active_user_for_webdav_account_test(&state, "team-webdav-cleanup-owner").await;
    let team_id = seed_team_for_webdav_account_test(&state, owner.id).await;

    webdav_account::ActiveModel {
        user_id: Set(owner.id),
        team_id: Set(Some(team_id)),
        username: Set("team-cleanup-webdav".to_string()),
        password_hash: Set(aster_forge_crypto::hash_password("team-cleanup-pass")
            .expect("team cleanup WebDAV password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("team WebDAV cleanup account should be inserted");

    let mut active_team =
        aster_drive::db::repository::team_repo::find_by_id(state.writer_db(), team_id)
            .await
            .expect("team should exist")
            .into_active_model();
    active_team.archived_at = Set(Some(now - chrono::Duration::days(2)));
    active_team
        .update(state.writer_db())
        .await
        .expect("team should be archived");
    state.runtime_config.apply(common::system_config_model(
        "team_archive_retention_days",
        "0",
    ));

    let deleted = aster_drive::services::workspace::team::cleanup_expired_archived_teams(&state)
        .await
        .expect("archived team cleanup should succeed");
    assert_eq!(deleted, 1);

    let remaining = webdav_account_repo::find_by_team(state.writer_db(), team_id)
        .await
        .expect("remaining team WebDAV account query should succeed");
    assert!(
        remaining.is_empty(),
        "purging an archived team must delete its WebDAV accounts"
    );
}

#[actix_web::test]
async fn test_team_webdav_account_rejects_personal_root_folder() {
    let state = common::setup().await;
    let team_state = state.clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let me_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let me_resp = test::call_service(&app, me_req).await;
    assert_eq!(me_resp.status(), 200);
    let me_body: Value = test::read_body_json(me_resp).await;
    let owner_id = me_body["data"]["id"].as_i64().unwrap();
    let team_id = seed_team_for_webdav_account_test(&team_state, owner_id).await;

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "name": "personal-root"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let personal_root_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "team_root_guard",
            "password": webdav_test_password("TEAM_ROOT_GUARD"),
            "root_folder_id": personal_root_id
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
}

#[actix_web::test]
async fn test_webdav_settings_returns_public_endpoint_when_configured() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["https://drive.example.com"]"#,
    ));
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts/settings")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;

    assert_eq!(body["data"]["prefix"], "/webdav");
    assert_eq!(
        body["data"]["endpoint"],
        "https://drive.example.com/webdav/"
    );
}

#[actix_web::test]
async fn test_webdav_settings_uses_matching_public_site_url_from_host() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["http://drive.example.com","http://panel.example.com"]"#,
    ));
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts/settings")
        .insert_header(("Host", "panel.example.com"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;

    assert_eq!(body["data"]["endpoint"], "http://panel.example.com/webdav/");
}

#[actix_web::test]
async fn test_webdav_settings_falls_back_to_relative_endpoint_without_public_site_url() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts/settings")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;

    assert_eq!(body["data"]["prefix"], "/webdav");
    assert_eq!(body["data"]["endpoint"], "/webdav/");
}

#[actix_web::test]
async fn test_webdav_account_list_resolves_nested_paths() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "A" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let a_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "B", "parent_id": a_id }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let b_id = body["data"]["id"].as_i64().unwrap();

    for (username, folder_id) in [("path_user_a", a_id), ("path_user_b", b_id)] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "username": username,
                "password": webdav_test_password("ROOT_PATH"),
                "root_folder_id": folder_id,
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
    }

    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts?limit=10&offset=0")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let items = body["data"]["items"].as_array().unwrap();
    let path_a = items
        .iter()
        .find(|i| i["username"] == "path_user_a")
        .unwrap()["root_folder_path"]
        .as_str()
        .unwrap();
    let path_b = items
        .iter()
        .find(|i| i["username"] == "path_user_b")
        .unwrap()["root_folder_path"]
        .as_str()
        .unwrap();
    assert_eq!(path_a, "/A");
    assert_eq!(path_b, "/A/B");
}

#[actix_web::test]
async fn test_webdav_account_rejects_duplicate_username_and_foreign_root_folder() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "dup_user",
            "password": webdav_test_password("DUPLICATE")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "dup_user",
            "password": webdav_test_password("DUPLICATE")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "other-user",
            "email": "other-user@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);

    let _ = confirm_latest_contact_verification!(app, db, mail_sender);

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": "other-user",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let other_token = common::extract_cookie(&resp, "aster_access").unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&other_token)))
        .insert_header(common::csrf_header_for(&other_token))
        .set_json(serde_json::json!({ "name": "Other Root" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let foreign_folder_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "foreign-root",
            "password": webdav_test_password("FOREIGN_ROOT"),
            "root_folder_id": foreign_folder_id,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status().is_client_error());
}

#[actix_web::test]
async fn test_webdav_account_auto_generated_password_and_disabled_test_rejected() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "auto-pass-user"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let password = body["data"]["password"].as_str().unwrap().to_string();
    assert_eq!(password.len(), 16);
    let account_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "auto-pass-user",
            "password": password
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/toggle"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "auto-pass-user",
            "password": body["data"]["password"]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status().is_client_error());
}

#[actix_web::test]
async fn test_webdav_account_test_connection() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    // 创建账号
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "test_conn",
            "password": webdav_test_password("TEST_CONNECTION")
        }))
        .to_request();
    test::call_service(&app, req).await;

    // 测试连接（正确密码）
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "test_conn",
            "password": webdav_test_password("TEST_CONNECTION")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // 测试连接（错误密码）
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "test_conn",
            "password": "wrong"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert!(resp.status() == 401 || resp.status() == 400);
}

#[actix_web::test]
async fn test_webdav_account_test_connection_enforces_account_management_boundary() {
    let state = common::setup().await;
    let account_state = state.clone();
    let app = create_test_app!(state);
    let (owner_token, _) = register_and_login!(app);

    let owner_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let owner_resp = test::call_service(&app, owner_req).await;
    let owner_body: Value = test::read_body_json(owner_resp).await;
    let owner_id = owner_body["data"]["id"].as_i64().unwrap();

    let personal_password = webdav_test_password("PERSONAL_BOUNDARY");
    let create_req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "username": "personal-boundary",
            "password": personal_password,
        }))
        .to_request();
    assert_eq!(test::call_service(&app, create_req).await.status(), 201);

    let foreign =
        seed_active_user_for_webdav_account_test(&account_state, "webdav-test-foreign").await;
    let (foreign_token, _) = login_user!(app, "webdav-test-foreign", "password123");

    let mut failure_bodies = Vec::new();
    for (username, password) in [
        ("personal-boundary", personal_password.as_str()),
        ("personal-boundary", "wrong-password"),
        ("missing-personal-boundary", "wrong-password"),
    ] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts/test")
            .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
            .insert_header(common::csrf_header_for(&foreign_token))
            .set_json(serde_json::json!({
                "username": username,
                "password": password,
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
        failure_bodies.push(test::read_body_json::<Value, _>(resp).await);
    }
    assert!(
        failure_bodies
            .windows(2)
            .all(|pair| pair[0]["code"] == pair[1]["code"] && pair[0]["msg"] == pair[1]["msg"])
    );

    let personal_account =
        webdav_account_repo::find_by_username(account_state.writer_db(), "personal-boundary")
            .await
            .unwrap()
            .unwrap();
    let mut broken_personal = personal_account.into_active_model();
    broken_personal.password_hash = Set("broken-password-hash".to_string());
    broken_personal
        .update(account_state.writer_db())
        .await
        .unwrap();
    let pre_verify_boundary_req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
        .insert_header(common::csrf_header_for(&foreign_token))
        .set_json(serde_json::json!({
            "username": "personal-boundary",
            "password": personal_password,
        }))
        .to_request();
    assert_eq!(
        test::call_service(&app, pre_verify_boundary_req)
            .await
            .status(),
        401,
        "ownership must be rejected before password hash verification"
    );

    let team_id = seed_team_for_webdav_account_test(&account_state, owner_id).await;
    let admin = seed_active_user_for_webdav_account_test(&account_state, "webdav-test-admin").await;
    add_team_member_for_webdav_account_test(
        &account_state,
        team_id,
        admin.id,
        TeamMemberRole::Admin,
    )
    .await;
    add_team_member_for_webdav_account_test(
        &account_state,
        team_id,
        foreign.id,
        TeamMemberRole::Member,
    )
    .await;
    let (admin_token, _) = login_user!(app, "webdav-test-admin", "password123");

    let team_password = webdav_test_password("TEAM_BOUNDARY");
    webdav_account::ActiveModel {
        user_id: Set(owner_id),
        team_id: Set(Some(team_id)),
        username: Set("team-boundary".to_string()),
        password_hash: Set(aster_forge_crypto::hash_password(&team_password)
            .expect("team boundary password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(account_state.writer_db())
    .await
    .expect("team boundary WebDAV account should be inserted");

    for token in [&owner_token, &admin_token] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts/test")
            .insert_header(("Cookie", common::access_cookie_header(token)))
            .insert_header(common::csrf_header_for(token))
            .set_json(serde_json::json!({
                "username": "team-boundary",
                "password": team_password,
            }))
            .to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 200);
    }

    let member_req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
        .insert_header(common::csrf_header_for(&foreign_token))
        .set_json(serde_json::json!({
            "username": "team-boundary",
            "password": team_password,
        }))
        .to_request();
    assert_eq!(test::call_service(&app, member_req).await.status(), 401);

    let member_password = webdav_test_password("TEAM_MEMBER_OWNED");
    webdav_account::ActiveModel {
        user_id: Set(foreign.id),
        team_id: Set(Some(team_id)),
        username: Set("team-member-owned".to_string()),
        password_hash: Set(aster_forge_crypto::hash_password(&member_password)
            .expect("member-owned team password should hash")),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(account_state.writer_db())
    .await
    .expect("member-owned team WebDAV account should be inserted");

    for token in [&foreign_token, &owner_token, &admin_token] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts/test")
            .insert_header(("Cookie", common::access_cookie_header(token)))
            .insert_header(common::csrf_header_for(token))
            .set_json(serde_json::json!({
                "username": "team-member-owned",
                "password": member_password,
            }))
            .to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 200);
    }

    aster_drive::services::workspace::team::remove_member(
        &account_state,
        team_id,
        foreign.id,
        foreign.id,
    )
    .await
    .expect("member should leave the team");

    let removed_member_req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/test")
        .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
        .insert_header(common::csrf_header_for(&foreign_token))
        .set_json(serde_json::json!({
            "username": "team-member-owned",
            "password": member_password,
        }))
        .to_request();
    assert_eq!(
        test::call_service(&app, removed_member_req).await.status(),
        401,
        "a removed team member must not test their former team WebDAV account"
    );
}

#[actix_web::test]
async fn test_webdav_account_test_connection_uses_auth_rate_limit_tier() {
    let state = common::setup().await;
    let setup_app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(setup_app);
    let password = webdav_test_password("AUTH_TIER");

    let create_req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "auth-tier-test",
            "password": password,
        }))
        .to_request();
    assert_eq!(
        test::call_service(&setup_app, create_req).await.status(),
        201
    );

    let rate_limit = RateLimitConfig {
        enabled: true,
        auth: RateLimitTier {
            seconds_per_request: NonZeroU64::new(60).unwrap(),
            burst_size: NonZeroU32::new(1).unwrap(),
        },
        api: RateLimitTier {
            seconds_per_request: NonZeroU64::new(1).unwrap(),
            burst_size: NonZeroU32::new(100).unwrap(),
        },
        ..RateLimitConfig::default()
    };
    let network_trust = state.config.network_trust.clone();
    let app = test::init_service(App::new().app_data(web::Data::new(state)).service(
        web::scope("/api/v1").service(aster_drive::api::routes::webdav_accounts::routes(
            &rate_limit,
            &network_trust,
        )),
    ))
    .await;

    for expected_status in [200, 429] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts/test")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "username": "auth-tier-test",
                "password": password,
            }))
            .to_request();
        assert_eq!(
            test::call_service(&app, req).await.status(),
            expected_status
        );
    }
}

#[actix_web::test]
async fn test_webdav_account_rejects_blank_username() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "   ",
            "password": webdav_test_password("BLANK_USERNAME")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["msg"], "WebDAV username cannot be empty");
}

#[actix_web::test]
async fn test_webdav_account_rejects_invalid_username_characters_and_oversize() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    // ':' 是 Basic auth user-id/password 分隔符，必须拒绝
    for username in ["colon:user", "用户", "bad\nnewline", &"a".repeat(65)] {
        let req = test::TestRequest::post()
            .uri("/api/v1/webdav-accounts")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({
                "username": username,
                "password": webdav_test_password("INVALID_USERNAME")
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400, "username {username:?} must be rejected");
    }

    // trim 后等于边界长度的用户名允许创建
    let padded = format!(" {} ", "a".repeat(64));
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": padded,
            "password": webdav_test_password("PADDED_USERNAME")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["username"], "a".repeat(64));
}

#[actix_web::test]
async fn test_webdav_account_enforces_minimum_client_provided_password_length() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    // 客户端自带密码短于 8 位必须拒绝
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "short-pass-user",
            "password": "short12"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .unwrap()
            .contains("at least 8 characters")
    );

    // 恰好 8 位是允许的边界
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "boundary-pass-user",
            "password": "12345678"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "8-character password must be accepted");
}

#[actix_web::test]
async fn test_webdav_account_access_mode_lifecycle_and_boundaries() {
    let state = common::setup().await;
    let account_state = state.clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    // Creation without access_mode defaults to read_write.
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "mode-lifecycle",
            "password": webdav_test_password("MODE_LIFECYCLE")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_write");
    let account_id = body["data"]["id"].as_i64().unwrap();

    // An explicit read_only creation is honored.
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "mode-readonly-birth",
            "password": webdav_test_password("MODE_READONLY"),
            "access_mode": "read_only"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_only");

    // Flipping to read_only succeeds and is audited.
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/access-mode"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_only");
    assert_eq!(
        webdav_audit_action_count(&account_state, AuditAction::WebdavAccountAccessModeUpdate).await,
        1
    );

    // An unknown mode is a stable validation error, not a silent default.
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/access-mode"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "admin" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        400,
        "an unknown access mode must be rejected as a validation error"
    );

    // Flipping back to read_write works and re-arms the account.
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/access-mode"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "read_write" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_write");

    // A missing account 404s.
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts/999999/access-mode")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 404);
}

#[actix_web::test]
async fn test_webdav_account_access_mode_rejects_foreign_and_team_mismatches() {
    let state = common::setup().await;
    let account_state = state.clone();
    let app = create_test_app!(state);
    let (owner_token, _) = register_and_login!(app);

    let me_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let me_resp = test::call_service(&app, me_req).await;
    let me_body: Value = test::read_body_json(me_resp).await;
    let owner_id = me_body["data"]["id"].as_i64().unwrap();
    let team_id = seed_team_for_webdav_account_test(&account_state, owner_id).await;

    let _foreign =
        seed_active_user_for_webdav_account_test(&account_state, "mode-boundary-foreign").await;
    let (foreign_token, _) = login_user!(app, "mode-boundary-foreign", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "username": "mode-owner-personal",
            "password": webdav_test_password("MODE_OWNER")
        }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 201);
    let personal =
        webdav_account_repo::find_by_username(account_state.writer_db(), "mode-owner-personal")
            .await
            .unwrap()
            .unwrap();

    // A foreign user must not flip someone else's personal account.
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/webdav-accounts/{}/access-mode",
            personal.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
        .insert_header(common::csrf_header_for(&foreign_token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    assert_eq!(
        test::call_service(&app, req).await.status(),
        403,
        "a foreign user must not change another user's account access mode"
    );

    // A personal account must not be managed through the team endpoint.
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{}/access-mode",
            personal.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 404);

    // Team account: owner flips it through the team endpoint.
    let team_password = webdav_test_password("MODE_TEAM");
    let team_account = webdav_account::ActiveModel {
        user_id: Set(owner_id),
        team_id: Set(Some(team_id)),
        username: Set("mode-team-account".to_string()),
        password_hash: Set(aster_forge_crypto::hash_password(&team_password)
            .expect("team mode password should hash")),
        root_folder_id: Set(None),
        access_mode: Set(aster_drive_model::types::WebdavAccessMode::ReadWrite),
        is_active: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(account_state.writer_db())
    .await
    .expect("team mode account should be inserted");

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{}/access-mode",
            team_account.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_only");
    assert_eq!(
        webdav_audit_action_count(
            &account_state,
            AuditAction::TeamWebdavAccountAccessModeUpdate
        )
        .await,
        1
    );

    // The team account must not be reachable through the personal endpoint.
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/webdav-accounts/{}/access-mode",
            team_account.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "access_mode": "read_write" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);
}

#[actix_web::test]
async fn test_webdav_account_patch_updates_root_folder_access_mode_and_audits() {
    let state = common::setup().await;
    let account_state = state.clone();
    let app = create_test_app!(state);
    let (token, _) = register_and_login!(app);

    let mut folder_ids = Vec::new();
    for name in ["Photos", "Work"] {
        let req = test::TestRequest::post()
            .uri("/api/v1/folders")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({ "name": name }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
        let body: Value = test::read_body_json(resp).await;
        folder_ids.push(body["data"]["id"].as_i64().unwrap());
    }
    let (photos_id, work_id) = (folder_ids[0], folder_ids[1]);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "scope-edit-user",
            "password": webdav_test_password("SCOPE_EDIT"),
            "root_folder_id": photos_id,
            "access_mode": "read_write"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let account_id = body["data"]["id"].as_i64().unwrap();

    let patch = |body: Value| {
        test::TestRequest::patch()
            .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(body)
            .to_request()
    };

    // Omitting root_folder_id must preserve the existing root folder while updating access_mode.
    let req = patch(serde_json::json!({ "access_mode": "read_only" }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["root_folder_id"], photos_id);
    assert_eq!(body["data"]["access_mode"], "read_only");
    assert!(body["data"].get("password").is_none());
    assert!(body["data"].get("password_hash").is_none());

    // Changing root_folder_id and access_mode together updates both, ignores username/password
    // injection attempts, and records before/after scope and paths in audit_logs.
    let req = patch(serde_json::json!({
        "root_folder_id": work_id,
        "access_mode": "read_write",
        "username": "hacked-username",
        "password": "hacked-password"
    }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["username"], "scope-edit-user");
    assert_eq!(body["data"]["root_folder_id"], work_id);
    assert_eq!(body["data"]["access_mode"], "read_write");
    assert!(body["data"].get("password").is_none());

    let details =
        latest_webdav_audit_details(&account_state, AuditAction::WebdavAccountUpdate).await;
    assert_eq!(details["old_root_folder_id"], photos_id);
    assert_eq!(details["old_root_folder_path"], "/Photos");
    assert_eq!(details["new_root_folder_id"], work_id);
    assert_eq!(details["new_root_folder_path"], "/Work");
    assert_eq!(details["old_access_mode"], "read_only");
    assert_eq!(details["new_access_mode"], "read_write");

    // Passing explicit null clears root_folder_id back to workspace root (all files).
    let req = patch(serde_json::json!({ "root_folder_id": null }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert!(body["data"]["root_folder_id"].is_null());

    let details =
        latest_webdav_audit_details(&account_state, AuditAction::WebdavAccountUpdate).await;
    assert_eq!(details["old_root_folder_id"], work_id);
    assert_eq!(details["old_root_folder_path"], "/Work");
    assert!(details["new_root_folder_id"].is_null());
    assert!(details["new_root_folder_path"].is_null());

    // Non-positive folder IDs are rejected with 400.
    let req = patch(serde_json::json!({ "root_folder_id": 0 }));
    assert_eq!(test::call_service(&app, req).await.status(), 400);

    // Independent edits must compose even when both requests start from the same state.
    let (scope_response, mode_response) = tokio::join!(
        test::call_service(
            &app,
            patch(serde_json::json!({ "root_folder_id": photos_id }))
        ),
        test::call_service(
            &app,
            patch(serde_json::json!({ "access_mode": "read_only" }))
        ),
    );
    assert_eq!(scope_response.status(), 200);
    assert_eq!(mode_response.status(), 200);
    let saved = webdav_account_repo::find_by_id(account_state.writer_db(), account_id)
        .await
        .unwrap();
    assert_eq!(saved.root_folder_id, Some(photos_id));
    assert_eq!(
        saved.access_mode,
        aster_drive_model::types::WebdavAccessMode::ReadOnly
    );

    // A purged root must not hide the account or silently grant access to the entire workspace.
    for uri in [
        format!("/api/v1/folders/{photos_id}"),
        format!("/api/v1/trash/folder/{photos_id}"),
    ] {
        let req = test::TestRequest::delete()
            .uri(&uri)
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .to_request();
        assert_eq!(test::call_service(&app, req).await.status(), 200);
    }
    let req = test::TestRequest::get()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let item = &body["data"]["items"][0];
    assert_eq!(item["root_folder_id"], photos_id);
    assert!(item["root_folder_path"].is_null());

    let req = patch(serde_json::json!({ "root_folder_id": photos_id }));
    assert_eq!(test::call_service(&app, req).await.status(), 404);
    let req = patch(serde_json::json!({ "access_mode": "read_write" }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["root_folder_id"], photos_id);

    let req = patch(serde_json::json!({ "root_folder_id": work_id }));
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    let details =
        latest_webdav_audit_details(&account_state, AuditAction::WebdavAccountUpdate).await;
    assert_eq!(details["old_root_folder_id"], photos_id);
    assert!(details["old_root_folder_path"].is_null());
    assert_eq!(details["new_root_folder_path"], "/Work");
}

#[actix_web::test]
async fn test_webdav_account_patch_enforces_workspace_and_team_boundaries() {
    let state = common::setup().await;
    let account_state = state.clone();
    let app = create_test_app!(state);
    let (owner_token, _) = register_and_login!(app);

    let me_req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    let me_body: Value = test::read_body_json(test::call_service(&app, me_req).await).await;
    let owner_id = me_body["data"]["id"].as_i64().unwrap();
    let team_id = seed_team_for_webdav_account_test(&account_state, owner_id).await;

    let member =
        seed_active_user_for_webdav_account_test(&account_state, "scope-team-member").await;
    add_team_member_for_webdav_account_test(
        &account_state,
        team_id,
        member.id,
        TeamMemberRole::Member,
    )
    .await;
    let (member_token, _) = login_user!(app, "scope-team-member", "password123");

    let _foreign =
        seed_active_user_for_webdav_account_test(&account_state, "scope-foreign-user").await;
    let (foreign_token, _) = login_user!(app, "scope-foreign-user", "password123");

    // Create a personal folder, a trashed personal folder, and two team folders.
    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "name": "OwnerPersonal" }))
        .to_request();
    let personal_folder_id = test::read_body_json::<Value, _>(test::call_service(&app, req).await)
        .await["data"]["id"]
        .as_i64()
        .unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "name": "TrashedPersonal" }))
        .to_request();
    let trashed_folder_id = test::read_body_json::<Value, _>(test::call_service(&app, req).await)
        .await["data"]["id"]
        .as_i64()
        .unwrap();
    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/folders/{trashed_folder_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let mut team_folder_ids = Vec::new();
    for name in ["TeamAlpha", "TeamBeta"] {
        let req = test::TestRequest::post()
            .uri(&format!("/api/v1/teams/{team_id}/folders"))
            .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
            .insert_header(common::csrf_header_for(&owner_token))
            .set_json(serde_json::json!({ "name": name }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
        let body: Value = test::read_body_json(resp).await;
        team_folder_ids.push(body["data"]["id"].as_i64().unwrap());
    }
    let (team_alpha_id, team_beta_id) = (team_folder_ids[0], team_folder_ids[1]);

    // Personal account
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "username": "scope-boundary-personal",
            "password": webdav_test_password("SCOPE_PERSONAL")
        }))
        .to_request();
    let personal_account_id = test::read_body_json::<Value, _>(test::call_service(&app, req).await)
        .await["data"]["id"]
        .as_i64()
        .unwrap();

    // Foreign user cannot edit owner's personal account.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{personal_account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&foreign_token)))
        .insert_header(common::csrf_header_for(&foreign_token))
        .set_json(serde_json::json!({ "root_folder_id": personal_folder_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);

    // Personal account rejects team folder (cross-workspace).
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{personal_account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "root_folder_id": team_alpha_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);

    // Personal account rejects soft-deleted (trashed) folder.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{personal_account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "root_folder_id": trashed_folder_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 404);

    // Personal account is not reachable via team endpoint.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{personal_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "root_folder_id": team_alpha_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 404);

    // Team accounts: one owned by team owner, one owned by regular member.
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "username": "scope-team-owner-dav",
            "password": webdav_test_password("SCOPE_TEAM_OWNER"),
            "root_folder_id": team_alpha_id
        }))
        .to_request();
    let owner_team_account_id =
        test::read_body_json::<Value, _>(test::call_service(&app, req).await).await["data"]["id"]
            .as_i64()
            .unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/teams/{team_id}/webdav-accounts"))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .set_json(serde_json::json!({
            "username": "scope-team-member-dav",
            "password": webdav_test_password("SCOPE_TEAM_MEMBER"),
            "root_folder_id": team_alpha_id
        }))
        .to_request();
    let member_team_account_id =
        test::read_body_json::<Value, _>(test::call_service(&app, req).await).await["data"]["id"]
            .as_i64()
            .unwrap();

    // Plain member must not edit another member's team account.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{owner_team_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .set_json(serde_json::json!({ "root_folder_id": team_beta_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);

    // Team account must not accept a personal folder (cross-workspace).
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{owner_team_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "root_folder_id": personal_folder_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);

    // Team account must not be reachable through the personal endpoint.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{owner_team_account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({ "root_folder_id": team_beta_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 403);

    // Team owner/manager can update a member's team account and it is audited with paths + team_id.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{member_team_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&owner_token)))
        .insert_header(common::csrf_header_for(&owner_token))
        .set_json(serde_json::json!({
            "root_folder_id": team_beta_id,
            "access_mode": "read_only"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["root_folder_id"], team_beta_id);
    assert_eq!(body["data"]["access_mode"], "read_only");

    let details =
        latest_webdav_audit_details(&account_state, AuditAction::TeamWebdavAccountUpdate).await;
    assert_eq!(details["team_id"], team_id);
    assert_eq!(details["old_root_folder_id"], team_alpha_id);
    assert_eq!(details["old_root_folder_path"], "/TeamAlpha");
    assert_eq!(details["new_root_folder_id"], team_beta_id);
    assert_eq!(details["new_root_folder_path"], "/TeamBeta");
    assert_eq!(details["old_access_mode"], "read_write");
    assert_eq!(details["new_access_mode"], "read_only");
}

/// End-to-end protocol proof: after warming the WebDAV auth cache on FolderA,
/// changing root_folder_id to FolderB immediately hides FolderA's files and
/// exposes FolderB's files, and clearing to null restores full workspace access.
#[actix_web::test]
async fn test_webdav_account_patch_scope_change_takes_effect_immediately_on_protocol() {
    use crate::client_e2e::start_real_webdav_server;
    use base64::Engine;

    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let mut folder_ids = Vec::new();
    for name in ["ScopeA", "ScopeB"] {
        let req = test::TestRequest::post()
            .uri("/api/v1/folders")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({ "name": name }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
        let body: Value = test::read_body_json(resp).await;
        folder_ids.push(body["data"]["id"].as_i64().unwrap());
    }
    let (scope_a_id, scope_b_id) = (folder_ids[0], folder_ids[1]);

    let password = webdav_test_password("LIVE_SCOPE");
    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "protocol-live-scope",
            "password": password
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let account_id = test::read_body_json::<Value, _>(resp).await["data"]["id"]
        .as_i64()
        .unwrap();

    let server = start_real_webdav_server(state.clone()).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("protocol-live-scope:{password}"));
    let basic = format!("Basic {encoded}");

    // Seed one file in ScopeA and one file in ScopeB while rooted at workspace root.
    for (path, content) in [
        ("ScopeA/only-a.txt", "secret A"),
        ("ScopeB/only-b.txt", "secret B"),
    ] {
        let resp = client
            .put(format!("{}/webdav/{path}", server.base_url))
            .header(reqwest::header::AUTHORIZATION, &basic)
            .body(content)
            .send()
            .await
            .expect("seed PUT should complete");
        assert!(resp.status().is_success());
    }

    // 1. Confine account to ScopeA and warm the auth cache by reading only-a.txt.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "root_folder_id": scope_a_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let resp_a = client
        .get(format!("{}/webdav/only-a.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET only-a.txt should complete");
    assert_eq!(resp_a.status(), reqwest::StatusCode::OK);
    assert_eq!(resp_a.text().await.unwrap(), "secret A");

    let resp_b = client
        .get(format!("{}/webdav/only-b.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET only-b.txt should complete");
    assert_eq!(resp_b.status(), reqwest::StatusCode::NOT_FOUND);

    // 2. Switch root_folder_id to ScopeB -> must take effect immediately even with hot cache.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "root_folder_id": scope_b_id }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let resp_a_after = client
        .get(format!("{}/webdav/only-a.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET old scope file should complete");
    assert_eq!(
        resp_a_after.status(),
        reqwest::StatusCode::NOT_FOUND,
        "old scope file must immediately become inaccessible after root_folder_id change"
    );

    let resp_b_after = client
        .get(format!("{}/webdav/only-b.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET new scope file should complete");
    assert_eq!(
        resp_b_after.status(),
        reqwest::StatusCode::OK,
        "new scope file must immediately become accessible after root_folder_id change"
    );
    assert_eq!(resp_b_after.text().await.unwrap(), "secret B");

    // 3. Clear root_folder_id to null -> full workspace access is immediately restored.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "root_folder_id": null }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    for (path, expected) in [
        ("ScopeA/only-a.txt", "secret A"),
        ("ScopeB/only-b.txt", "secret B"),
    ] {
        let resp = client
            .get(format!("{}/webdav/{path}", server.base_url))
            .header(reqwest::header::AUTHORIZATION, &basic)
            .send()
            .await
            .expect("GET full-workspace file should complete");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), expected);
    }

    server.stop().await;
}

/// The full product chain: a read_only account is denied protocol mutations
/// with 403 while reads keep working on the real WebDAV surface.
#[actix_web::test]
async fn test_webdav_account_access_mode_read_only_protocol_enforcement() {
    use crate::client_e2e::start_real_webdav_server;

    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/webdav-accounts")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "username": "protocol-readonly",
            "password": webdav_test_password("PROTOCOL_READONLY")
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let account_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}/access-mode"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let account = webdav_account_repo::find_by_id(state.writer_db(), account_id)
        .await
        .unwrap();
    assert_eq!(
        account.access_mode,
        aster_drive_model::types::WebdavAccessMode::ReadOnly
    );

    let server = start_real_webdav_server(state.clone()).await;
    let client = aster_forge_http::HttpClient::builder()
        .build()
        .expect("test HTTP client");
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!(
        "protocol-readonly:{}",
        webdav_test_password("PROTOCOL_READONLY")
    ));
    let basic = format!("Basic {encoded}");

    let response = client
        .put(format!("{}/webdav/protocol.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .body("blocked content")
        .send()
        .await
        .expect("protocol PUT request should complete");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a read-only account must receive 403 on PUT"
    );

    let response = client
        .request(
            reqwest::Method::from_bytes(b"MKCOL").expect("MKCOL method should be valid"),
            format!("{}/webdav/blocked-collection/", server.base_url),
        )
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("protocol MKCOL request should complete");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a read-only account must receive 403 on MKCOL"
    );

    let response = client
        .request(
            reqwest::Method::from_bytes(b"PROPFIND").expect("PROPFIND method should be valid"),
            format!("{}/webdav/", server.base_url),
        )
        .header(reqwest::header::AUTHORIZATION, &basic)
        .header("Depth", "0")
        .body(r#"<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#)
        .send()
        .await
        .expect("protocol PROPFIND request should complete");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::MULTI_STATUS,
        "reads must keep working for a read-only account"
    );

    server.stop().await;
}

/// A unique conflict at INSERT time (stood in for by an extra unique index the username
/// pre-check does not know about) is reported as `webdav.username_exists`; other insert
/// failures keep their database error.
#[actix_web::test]
async fn test_webdav_account_insert_conflict_maps_to_username_exists() {
    use aster_drive::api::api_error_code::ApiErrorCode;
    use aster_drive_model::types::WebdavAccessMode;
    use sea_orm::ConnectionTrait;

    let state = common::setup().await;
    let owner = common::create_test_account(
        &state,
        "davconflict",
        "davconflict@example.com",
        "owner-password",
    )
    .await
    .unwrap();
    let db = state.writer_db();
    let create = |username: &'static str| {
        aster_drive::services::webdav::account::create(
            &state,
            owner.id,
            username,
            Some("webdav-password"),
            None,
            WebdavAccessMode::ReadWrite,
        )
    };
    create("dav-first").await.unwrap();
    db.execute_unprepared(
        "CREATE UNIQUE INDEX test_webdav_accounts_unique_owner ON webdav_accounts (user_id)",
    )
    .await
    .unwrap();

    let Err(error) = create("dav-second").await else {
        panic!("the insert collides on the extra unique index");
    };
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::WebdavUsernameExists,
        "{error:?}"
    );

    // The BEFORE INSERT failure fires ahead of any unique check.
    common::install_row_trigger(
        db,
        "fail_webdav_account_insert",
        "BEFORE INSERT",
        "webdav_accounts",
        "NEW.username = 'dav-third'",
        common::injected_trigger_failure(db),
    )
    .await;
    let Err(error) = create("dav-third").await else {
        panic!("the insert failed");
    };
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
}
