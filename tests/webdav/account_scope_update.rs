//! WebDAV 账号访问范围、访问模式与启用状态的 PATCH 更新测试。

use super::accounts::{
    add_team_member_for_webdav_account_test, seed_active_user_for_webdav_account_test,
    seed_team_for_webdav_account_test, webdav_test_password,
};
use crate::common;
use actix_web::test;
use aster_drive::db::repository::webdav_account_repo;
use aster_drive_model::entities::audit_log;
use aster_drive_model::types::{AuditAction, TeamMemberRole};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde_json::Value;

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

    // An empty patch is rejected instead of writing a no-op update.
    let req = patch(serde_json::json!({}));
    assert_eq!(test::call_service(&app, req).await.status(), 400);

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

    // is_active updates through the same PATCH and records before/after state.
    let req = patch(serde_json::json!({ "is_active": false }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], false);
    assert!(body["data"]["root_folder_id"].is_null());
    let details =
        latest_webdav_audit_details(&account_state, AuditAction::WebdavAccountUpdate).await;
    assert_eq!(details["old_is_active"], true);
    assert_eq!(details["new_is_active"], false);

    let req = patch(serde_json::json!({ "is_active": true }));
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["is_active"], true);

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

    // Plain members can edit the team accounts they created themselves.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/teams/{team_id}/webdav-accounts/{member_team_account_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&member_token)))
        .insert_header(common::csrf_header_for(&member_token))
        .set_json(serde_json::json!({ "access_mode": "read_only" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["access_mode"], "read_only");
    assert_eq!(body["data"]["root_folder_id"], team_alpha_id);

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
            "access_mode": "read_write",
            "is_active": false
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["root_folder_id"], team_beta_id);
    assert_eq!(body["data"]["access_mode"], "read_write");
    assert_eq!(body["data"]["is_active"], false);

    let details =
        latest_webdav_audit_details(&account_state, AuditAction::TeamWebdavAccountUpdate).await;
    assert_eq!(details["team_id"], team_id);
    assert_eq!(details["old_root_folder_id"], team_alpha_id);
    assert_eq!(details["old_root_folder_path"], "/TeamAlpha");
    assert_eq!(details["new_root_folder_id"], team_beta_id);
    assert_eq!(details["new_root_folder_path"], "/TeamBeta");
    assert_eq!(details["old_access_mode"], "read_only");
    assert_eq!(details["new_access_mode"], "read_write");
    assert_eq!(details["old_is_active"], true);
    assert_eq!(details["new_is_active"], false);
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

    // 4. Disabling the account via PATCH takes effect immediately on the protocol surface.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "is_active": false }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    let disabled = client
        .get(format!("{}/webdav/ScopeA/only-a.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET on disabled account should complete");
    assert_eq!(
        disabled.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "disabling an account must immediately reject its credentials"
    );

    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/webdav-accounts/{account_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "is_active": true }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    let reenabled = client
        .get(format!("{}/webdav/ScopeA/only-a.txt", server.base_url))
        .header(reqwest::header::AUTHORIZATION, &basic)
        .send()
        .await
        .expect("GET on re-enabled account should complete");
    assert_eq!(reenabled.status(), reqwest::StatusCode::OK);

    server.stop().await;
}
