//! Administrator user listing: email standing filter and verification-time projection.
#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::common;

use actix_web::test;
use aster_drive::config::{mail, site_url};
use aster_drive::runtime::PrimaryAppState;
use serde_json::Value;
use std::sync::Arc;

fn without_auth_rate_limit(state: &PrimaryAppState) -> PrimaryAppState {
    let mut config = (*state.config).clone();
    config.rate_limit.auth.enabled = false;
    PrimaryAppState {
        config: Arc::new(config),
        ..state.clone()
    }
}

fn configure_mail_and_site(state: &PrimaryAppState) {
    state.runtime_config.apply(common::system_config_model(
        site_url::PUBLIC_SITE_URL_KEY,
        r#"["https://drive.example.test"]"#,
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.test",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.test",
    ));
}

macro_rules! invite_and_accept {
    ($app:expr, $admin_token:expr, $state:expr, $mailbox:expr, $username:expr, $email:expr) => {{
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/users/invitations")
            .insert_header(("Cookie", common::access_cookie_header(&$admin_token)))
            .insert_header(common::csrf_header_for(&$admin_token))
            .set_json(serde_json::json!({ "email": $email }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 201, "create invitation should return 201");
        common::flush_mail_outbox_with(
            $state.writer_db(),
            &$state.runtime_config,
            &$state.mail_sender,
        )
        .await;
        let message = $mailbox
            .messages()
            .into_iter()
            .rev()
            .find(|message| message.to.address == $email)
            .expect("invitation mail should be sent");
        let (_, rest) = message
            .text_body
            .split_once("/invite#token=")
            .expect("invitation mail should carry the fragment link");
        let token: String = rest
            .chars()
            .take_while(|ch| !matches!(ch, '"' | '\'' | '<' | '>' | '&' | ' ' | '\r' | '\n'))
            .collect();
        let req = test::TestRequest::post()
            .uri(&format!(
                "/api/v1/auth/invitations/{}/accept",
                urlencoding::encode(&token)
            ))
            .set_json(serde_json::json!({
                "username": $username,
                "password": "password123"
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(status, 201, "accept invitation should return 201: {body}");
        body["data"]["id"].as_i64().unwrap()
    }};
}

macro_rules! list_users {
    ($app:expr, $token:expr, $query:expr) => {{
        let req = test::TestRequest::get()
            .uri(&format!("/api/v1/admin/users?limit=50&{}", $query))
            .insert_header(("Cookie", common::access_cookie_header(&$token)))
            .insert_header(common::csrf_header_for(&$token))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        (status, body)
    }};
}

#[actix_web::test]
async fn admin_user_list_filters_by_email_standing_and_reports_verification_time() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_mail_and_site(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let assumed_id = admin_create_user!(
        app,
        admin_token,
        "assumed-user",
        "assumed@example.com",
        "password123"
    );
    let proven_id = invite_and_accept!(
        app,
        admin_token,
        state,
        mailbox,
        "proven-user",
        "proven@example.com"
    );
    let unchecked_id = invite_and_accept!(
        app,
        admin_token,
        state,
        mailbox,
        "unchecked-user",
        "unchecked@example.com"
    );

    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{unchecked_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "email_verified": false }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        status, 200,
        "unproving a proven address should succeed: {body}"
    );
    assert_eq!(body["data"]["email_standing"], "unchecked");
    assert_eq!(body["data"]["email_verified"], false);
    assert!(body["data"]["email_verified_at"].is_null());

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "awaiting-user",
            "email": "awaiting@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["requires_activation"], true);

    let (status, body) = list_users!(app, admin_token, "standing=proven");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 1);
    let proven = &body["data"]["items"][0];
    assert_eq!(proven["id"], proven_id);
    assert_eq!(proven["username"], "proven-user");
    assert_eq!(proven["email_standing"], "proven");
    assert_eq!(proven["email_verified"], true);
    let verified_at = proven["email_verified_at"]
        .as_str()
        .expect("a proven address reports its verification time");
    assert!(!verified_at.is_empty());

    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/admin/users/{proven_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email_verified_at"], verified_at);

    let (status, body) = list_users!(app, admin_token, "standing=assumed");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 2);
    let items = body["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(item["email_standing"], "assumed");
        assert_eq!(item["email_verified"], true);
        assert!(item["email_verified_at"].is_null());
    }

    let (status, body) = list_users!(app, admin_token, "standing=assumed&role=admin");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["username"], "testuser");

    let (status, body) = list_users!(app, admin_token, "standing=unchecked");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], unchecked_id);
    assert_eq!(body["data"]["items"][0]["email_verified"], false);
    assert!(body["data"]["items"][0]["email_verified_at"].is_null());

    let (status, body) = list_users!(app, admin_token, "standing=awaiting_activation");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["username"], "awaiting-user");
    assert_eq!(body["data"]["items"][0]["email_verified"], false);
    assert!(body["data"]["items"][0]["email_verified_at"].is_null());

    let (status, body) = list_users!(app, admin_token, "standing=assumed&keyword=assumed-user");
    assert_eq!(status, 200);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], assumed_id);

    let req = test::TestRequest::get()
        .uri("/api/v1/admin/users?standing=bogus")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    assert_service_status!(app, req, 400, "unknown standing values are refused");
}

#[actix_web::test]
async fn admin_user_list_refuses_standing_filter_for_plain_accounts() {
    let state = common::setup().await;
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);
    admin_create_user!(
        app,
        admin_token,
        "plain-user",
        "plain@example.com",
        "password123"
    );
    let (user_token, _) = login_user!(app, "plain-user", "password123");

    let req = test::TestRequest::get()
        .uri("/api/v1/admin/users?standing=proven")
        .insert_header(("Cookie", common::access_cookie_header(&user_token)))
        .insert_header(common::csrf_header_for(&user_token))
        .to_request();
    assert_service_status!(app, req, 403);
}
