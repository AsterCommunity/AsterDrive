//! Registration identity conflicts on Forge's account table.
use crate::common;

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use serde_json::Value;

#[actix_web::test]
async fn duplicate_username_and_email_conflicts_are_reported() {
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["http://localhost"]"#,
    ));
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();

    let username_err = aster_drive::services::auth::local::register(
        &state,
        "alice",
        "alice@example.com",
        "password123",
    )
    .await
    .unwrap();
    assert_eq!(username_err.username, "alice");
    let err = aster_drive::services::auth::local::register(
        &state,
        "alice",
        "other@example.com",
        "password123",
    )
    .await
    .unwrap_err();
    assert_eq!(err.api_error_code(), ApiErrorCode::AuthUsernameExists);

    let err = aster_drive::services::auth::local::register(
        &state,
        "bobby",
        "alice@example.com",
        "password123",
    )
    .await
    .unwrap_err();
    assert_eq!(err.api_error_code(), ApiErrorCode::AuthIdentifierExists);
}

#[actix_web::test]
async fn registration_validation_rejects_short_and_symbol_usernames() {
    let state = common::setup().await;
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    for username in ["abc", "a".repeat(17).as_str()] {
        let err = aster_drive::services::auth::local::register(
            &state,
            username,
            "valid@example.com",
            "password123",
        )
        .await
        .unwrap_err();
        assert_eq!(err.api_error_code(), ApiErrorCode::BadRequest);
    }
}

#[actix_web::test]
async fn registration_response_hides_conflicting_email_via_api() {
    let state = common::setup().await;
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    common::create_test_account(&state, "alice", "alice@example.com", "password123")
        .await
        .unwrap();
    let app = create_test_app!(state.clone());
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "carol",
            "email": "alice@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let code = resp.status().as_u16();
    let body: Value = test::read_body_json(resp).await;
    assert!(
        code == 201 || code == 400 || code == 409,
        "unexpected registration status {code}: {body}"
    );
    if let Some(code) = body["code"].as_str() {
        assert_ne!(code, "auth.email_exists");
    }
}
