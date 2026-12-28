//! Forge account-kernel session regressions over the real Drive migration schema and HTTP router.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::common;

use actix_web::test;
use aster_drive::runtime::PrimaryAppState;

async fn login_user(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = actix_web::dev::ServiceResponse<impl actix_web::body::MessageBody>,
        Error = impl std::fmt::Debug,
    >,
    identifier: &str,
    password: &str,
) -> (String, String) {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": password
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "login should succeed");
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let refresh = common::extract_cookie(&resp, "drive-refresh").expect("refresh cookie");
    (access, refresh)
}

async fn fixture() -> PrimaryAppState {
    let state = common::setup().await;
    common::create_test_account(&state, "forge-user", "forge@example.com", "password123")
        .await
        .expect("fixture account");
    state
}

#[actix_web::test]
async fn login_sets_forge_cookies_and_me_authenticates() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let (access, refresh) = login_user(&app, "forge-user", "password123").await;
    assert!(!access.is_empty());
    assert!(!refresh.is_empty());

    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["username"], "forge-user");
}

#[actix_web::test]
async fn refresh_requires_csrf_and_rotates_refresh_token() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let (_access, refresh) = login_user(&app, "forge-user", "password123").await;

    let missing_csrf = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header(("Cookie", format!("drive-refresh={refresh}")))
            .to_request(),
    )
    .await;
    assert_eq!(missing_csrf.status(), 403);

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/refresh")
            .insert_header(("Cookie", common::refresh_cookie_header(&refresh)))
            .insert_header(common::csrf_header_for(&refresh))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let new_access = common::extract_cookie(&resp, "drive-access").expect("rotated access");
    let new_refresh = common::extract_cookie(&resp, "drive-refresh").expect("rotated refresh");
    assert!(!new_access.is_empty());
    assert!(!new_refresh.is_empty());
    assert_ne!(refresh, new_refresh);
}

#[actix_web::test]
async fn logout_revokes_session_and_clears_cookies() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let (access, refresh) = login_user(&app, "forge-user", "password123").await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/logout")
            .insert_header((
                "Cookie",
                common::access_and_refresh_cookie_header(&access, &refresh),
            ))
            .insert_header(common::csrf_header_for(&access))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert!(common::extract_cookie(&resp, "drive-access").is_none());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_none());

    assert_service_status!(
        app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request(),
        401
    );
}

#[actix_web::test]
async fn sessions_list_and_revoke_specific_device() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    let (access_a, refresh_a) = login_user(&app, "forge-user", "password123").await;
    let (access_b, _refresh_b) = login_user(&app, "forge-user", "password123").await;

    let list = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/sessions")
            .insert_header(("Cookie", common::access_cookie_header(&access_a)))
            .to_request(),
    )
    .await;
    assert_eq!(list.status(), 200);
    let body: serde_json::Value = test::read_body_json(list).await;
    let sessions = body["data"].as_array().expect("session array");
    assert!(sessions.len() >= 2);
    assert!(sessions.iter().any(|s| s["is_current"] == true));
    let other_id = sessions
        .iter()
        .find(|s| s["is_current"] == false)
        .and_then(|s| s["id"].as_str())
        .expect("other session id")
        .to_string();

    let revoke = test::call_service(
        &app,
        test::TestRequest::delete()
            .uri(&format!("/api/v1/auth/sessions/{other_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&access_a)))
            .insert_header(common::csrf_header_for(&access_a))
            .to_request(),
    )
    .await;
    assert_eq!(revoke.status(), 200);

    assert_service_status!(
        app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access_b)))
            .to_request(),
        401
    );
    let me_a = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access_a)))
            .to_request(),
    )
    .await;
    assert_eq!(me_a.status(), 200);
    let _ = refresh_a;
}

#[actix_web::test]
async fn invalid_credentials_are_generic() {
    let state = fixture().await;
    let app = create_test_app!(state.clone());
    for password in ["wrong-password", "password123"] {
        let identifier = if password == "password123" {
            "missing-user"
        } else {
            "forge-user"
        };
        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "identifier": identifier,
                "password": password
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 401);
    }
}
