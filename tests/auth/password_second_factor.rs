//! Changing your own password on `PUT /api/v1/auth/password` when the account has TOTP: the
//! request needs the TOTP code, and email codes or recovery codes never stand in for it.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]

use crate::common;

use actix_web::test;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::mfa::totp;
use serde_json::Value;

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

async fn login(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    identifier: &str,
    password: &str,
) -> Response {
    login_from(app, identifier, password, "127.0.0.1").await
}

async fn login_from(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    identifier: &str,
    password: &str,
    ip: &str,
) -> Response {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr(format!("{ip}:12345").parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": password
        }))
        .to_request();
    test::call_service(app, req).await
}

async fn enable_totp(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
) -> (String, Vec<String>) {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "TOTP setup start should succeed");
    let body: Value = test::read_body_json(resp).await;
    let secret = body["data"]["secret"]
        .as_str()
        .expect("TOTP secret")
        .to_string();
    let code = totp::code_for_time(
        &totp::decode_secret(&secret).expect("secret should decode"),
        aster_drive::runtime::test_support::test_now(),
    )
    .expect("TOTP code should generate");
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(serde_json::json!({
            "flow_token": body["data"]["flow_token"],
            "code": code
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "TOTP setup finish should succeed");
    let body: Value = test::read_body_json(resp).await;
    let recovery = body["data"]["recovery_codes"]
        .as_array()
        .expect("recovery codes")
        .iter()
        .map(|value| value.as_str().expect("code").to_string())
        .collect();
    (secret, recovery)
}

async fn change_password(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
    current_password: &str,
    new_password: &str,
    code: Option<&str>,
) -> Response {
    let mut body = serde_json::json!({
        "current_password": current_password,
        "new_password": new_password
    });
    if let Some(code) = code {
        body["code"] = serde_json::json!(code);
    }
    let req = test::TestRequest::put()
        .uri("/api/v1/auth/password")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(body)
        .to_request();
    test::call_service(app, req).await
}

fn totp_code(secret: &str, offset_secs: i64) -> String {
    totp::code_for_time(
        &totp::decode_secret(secret).expect("secret should decode"),
        aster_drive::runtime::test_support::test_now() + chrono::Duration::seconds(offset_secs),
    )
    .expect("TOTP code should generate")
}

async fn create_totp_account(state: &PrimaryAppState) {
    common::create_test_account(state, "totpchange", "totpchange@example.com", "password123")
        .await
        .expect("TOTP account");
}

#[actix_web::test]
async fn password_change_for_totp_account_requires_and_verifies_totp_code() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    create_totp_account(&state).await;
    let (identifier, password) = ("totpchange", "password123");
    let resp = login(&app, identifier, password).await;
    assert_eq!(resp.status(), 200);
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let (secret, _) = enable_totp(&app, &access).await;

    let missing = change_password(&app, &access, password, "newsecret456", None).await;
    assert_eq!(missing.status(), 401, "missing TOTP code must be refused");
    let body: Value = test::read_body_json(missing).await;
    assert_eq!(body["code"], "auth.mfa_factor_required");

    let malformed = change_password(&app, &access, password, "newsecret456", Some("123")).await;
    assert_eq!(
        malformed.status(),
        401,
        "malformed TOTP code must be refused"
    );
    let body: Value = test::read_body_json(malformed).await;
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    let code = totp_code(&secret, 30);
    let changed = change_password(&app, &access, password, "newsecret456", Some(&code)).await;
    assert_eq!(
        changed.status(),
        200,
        "valid TOTP code should change password"
    );
    assert!(
        common::extract_cookie(&changed, "drive-access").is_some(),
        "password change should rotate the session cookie"
    );
}

#[actix_web::test]
async fn password_change_for_totp_account_replaces_the_login_password() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    create_totp_account(&state).await;
    let (identifier, password) = ("totpchange", "password123");
    let resp = login(&app, identifier, password).await;
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let (secret, _) = enable_totp(&app, &access).await;

    let code = totp_code(&secret, 30);
    let changed = change_password(&app, &access, password, "newsecret456", Some(&code)).await;
    assert_eq!(changed.status(), 200);

    let old = login_from(&app, identifier, password, "127.0.0.2").await;
    assert_eq!(old.status(), 401, "the old password no longer signs in");
    let new = login_from(&app, identifier, "newsecret456", "127.0.0.3").await;
    assert_eq!(new.status(), 200, "the new password asks for TOTP");
    let body: Value = test::read_body_json(new).await;
    assert_eq!(body["data"]["status"], "mfa_required");
}

#[actix_web::test]
async fn password_change_rejects_recovery_and_email_code_as_second_factor() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    create_totp_account(&state).await;
    let (identifier, password) = ("totpchange", "password123");
    let resp = login(&app, identifier, password).await;
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let (secret, recovery_codes) = enable_totp(&app, &access).await;
    let recovery_code = recovery_codes.first().expect("a recovery code").clone();

    let recovered = change_password(
        &app,
        &access,
        password,
        "newsecret456",
        Some(&recovery_code),
    )
    .await;
    assert_eq!(
        recovered.status(),
        401,
        "recovery codes cannot confirm a password change"
    );
    let body: Value = test::read_body_json(recovered).await;
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    let email_code = "12345678";
    let emailed = change_password(&app, &access, password, "newsecret456", Some(email_code)).await;
    assert_eq!(
        emailed.status(),
        401,
        "email codes cannot confirm a password change"
    );
    let body: Value = test::read_body_json(emailed).await;
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    let code = totp_code(&secret, 30);
    let changed = change_password(&app, &access, password, "newsecret456", Some(&code)).await;
    assert_eq!(
        changed.status(),
        200,
        "a TOTP code still completes the change"
    );
}

#[actix_web::test]
async fn password_change_for_account_without_totp_needs_no_code() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    common::create_test_account(&state, "nototp", "nototp@example.com", "password123")
        .await
        .expect("account without TOTP");
    let resp = login(&app, "nototp", "password123").await;
    assert_eq!(resp.status(), 200);
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");

    let changed = change_password(&app, &access, "password123", "newsecret456", None).await;
    assert_eq!(changed.status(), 200);
    assert_eq!(login(&app, "nototp", "newsecret456").await.status(), 200);
}
