//! Email-code MFA fallback for TOTP accounts: `auth_email_code_login_allow_totp_fallback`
//! controls whether accounts with TOTP are offered and accept email codes, while accounts without
//! TOTP always get the email-code second factor when the feature and mail are enabled.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use crate::common;

use actix_web::test;
use aster_drive::config::auth_runtime::{
    AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::mfa::totp;
use serde_json::Value;

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

fn configure_email_code_login(state: &PrimaryAppState, allow_totp_fallback: bool) {
    common::configure_test_mail_delivery(state);
    state.runtime_config.apply(common::system_config_model(
        AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
        "true",
    ));
    state.runtime_config.apply(common::system_config_model(
        AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
        if allow_totp_fallback { "true" } else { "false" },
    ));
}

async fn password_login(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    identifier: &str,
) -> (actix_web::cookie::Cookie<'static>, Value) {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "password login should return 200");
    let pending = resp
        .response()
        .cookies()
        .find(|cookie| cookie.name().contains("-pending-sign-in-"))
        .expect("email-code login should set a pending-sign-in cookie")
        .into_owned();
    let body: Value = test::read_body_json(resp).await;
    (pending, body)
}

fn method_list(body: &Value) -> Vec<&str> {
    body["data"]["methods"]
        .as_array()
        .expect("mfa_required methods")
        .iter()
        .map(|value| value.as_str().expect("method string"))
        .collect()
}

async fn enable_totp(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
) {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "TOTP setup start should succeed");
    let body: Value = test::read_body_json(resp).await;
    let secret = body["data"]["secret"].as_str().expect("TOTP secret");
    let code = totp::code_for_time(
        &totp::decode_secret(secret).expect("secret should decode"),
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
}

async fn send_email_code(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    pending: &actix_web::cookie::Cookie<'_>,
    flow_token: &str,
) -> Response {
    let cookie = format!("{}={}", pending.name(), pending.value());
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/email-code/send")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", cookie))
        .set_json(serde_json::json!({ "flow_token": flow_token }))
        .to_request();
    test::call_service(app, req).await
}

async fn verify_email_code(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    pending: &actix_web::cookie::Cookie<'_>,
    flow_token: &str,
    code: &str,
) -> Response {
    let cookie = format!("{}={}", pending.name(), pending.value());
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/verify")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", cookie))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "method": "email_code",
            "code": code
        }))
        .to_request();
    test::call_service(app, req).await
}

fn eight_digit_code(message: &aster_forge_mail::MailMessage) -> String {
    fn scan(text: &str) -> Option<String> {
        let mut digits = String::new();
        for character in text.chars() {
            if character.is_ascii_digit() {
                digits.push(character);
                if digits.len() == 8 {
                    return Some(digits);
                }
            } else {
                digits.clear();
            }
        }
        None
    }
    scan(&message.text_body)
        .or_else(|| scan(&message.html_body))
        .expect("email-code mail should contain an 8-digit code")
}

#[actix_web::test]
async fn fallback_switch_controls_email_code_for_totp_accounts_only() {
    for allow_totp_fallback in [false, true] {
        let (state, mailbox) = common::setup_with_mailbox().await;
        let app = create_test_app!(state.clone());
        let plain = common::create_test_account(
            &state,
            "plainuser",
            "plainuser@example.com",
            "password123",
        )
        .await
        .expect("plain account");
        let totp_user =
            common::create_test_account(&state, "totpuser", "totpuser@example.com", "password123")
                .await
                .expect("TOTP account");

        let req = test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(serde_json::json!({
                "identifier": "totpuser",
                "password": "password123"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
        enable_totp(&app, &access).await;

        configure_email_code_login(&state, allow_totp_fallback);

        let (plain_pending, plain_body) = password_login(&app, "plainuser").await;
        assert_eq!(plain_body["data"]["status"], "mfa_required");
        assert!(
            method_list(&plain_body).contains(&"email_code"),
            "an account without TOTP offers email code regardless of the fallback switch"
        );

        let (totp_pending, totp_body) = password_login(&app, "totpuser").await;
        assert_eq!(totp_body["data"]["status"], "mfa_required");
        let methods = method_list(&totp_body);
        assert!(methods.contains(&"totp"));
        assert_eq!(
            methods.contains(&"email_code"),
            allow_totp_fallback,
            "TOTP accounts offer email code only when the fallback switch is on: {methods:?}"
        );

        let flow_token = totp_body["data"]["flow_token"]
            .as_str()
            .expect("flow token");
        let sent = send_email_code(&app, &totp_pending, flow_token).await;
        if allow_totp_fallback {
            assert_eq!(sent.status(), 200, "fallback on should mail a code");
            common::flush_mail_outbox_with(
                state.writer_db(),
                &state.runtime_config,
                &state.mail_sender,
            )
            .await;
            let code = eight_digit_code(&mailbox.last_message().expect("email code mail"));
            let verified = verify_email_code(&app, &totp_pending, flow_token, &code).await;
            assert_eq!(
                verified.status(),
                200,
                "email code fallback should complete the TOTP account's sign-in"
            );
            assert!(common::extract_cookie(&verified, "drive-access").is_some());
        } else {
            assert_eq!(
                sent.status(),
                401,
                "fallback off should not mail an email code to a TOTP account"
            );
            common::flush_mail_outbox_with(
                state.writer_db(),
                &state.runtime_config,
                &state.mail_sender,
            )
            .await;
            assert!(
                mailbox.messages().is_empty(),
                "no mail should be sent for a refused email-code request"
            );
            let verified = verify_email_code(&app, &totp_pending, flow_token, "12345678").await;
            assert_eq!(
                verified.status(),
                401,
                "fallback off should reject an email-code proof for a TOTP account"
            );
        }

        // The plain account still receives email codes with the switch in either position.
        let plain_token = plain_body["data"]["flow_token"]
            .as_str()
            .expect("flow token");
        assert_eq!(
            send_email_code(&app, &plain_pending, plain_token)
                .await
                .status(),
            200,
            "an account without TOTP keeps email-code MFA"
        );
        let _ = (plain, totp_user);
    }
}
