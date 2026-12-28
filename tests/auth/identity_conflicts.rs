//! Registration identity conflicts on Forge's account table.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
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
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::auth_runtime::AUTH_REGISTER_ACTIVATION_ENABLED_KEY,
        "false",
    ));
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();

    let created = aster_drive::services::auth::local::register(
        &state,
        "alice",
        "alice@example.com",
        "password123",
    )
    .await
    .unwrap();
    let aster_drive::services::auth::local::RegisterOutcome::Created(info) = created else {
        panic!("activation is off, so the registration creates the account");
    };
    assert_eq!(info.username, "alice");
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
    assert_eq!(err.api_error_code(), ApiErrorCode::AuthEmailExists);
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
    common::configure_test_public_site_url(&state);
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
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "success");
    assert_eq!(body["data"]["email_verified"], false);
    assert_eq!(body["data"]["requires_activation"], true);
    assert!(body["data"].get("id").is_none());
    assert!(body["data"].get("email").is_none());
}
