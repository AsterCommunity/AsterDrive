//! `/auth/me` session hints: the factor that confirms the account in place and a due access
//! review, plus the restriction-specific errors of refused session proofs.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};

use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::test;
use aster_drive::config::auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY;
use aster_drive::db::repository::passkey_repo;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use aster_drive::services::auth::mfa::totp;
use aster_drive_model::entities::passkey;
use aster_drive_model::types::{AuditAction, StoredPasskeyCredential};
use base64::Engine as _;
use sea_orm::{ActiveModelTrait, ConnectionTrait as _, EntityTrait as _, Set};
use serde_json::{Value, json};
use webauthn_authenticator_rs::prelude::{Url, WebauthnAuthenticator};
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};
use webauthn_rs_proto::{AllowCredentials, ResidentKeyRequirement};

const TEST_BROWSER_ORIGIN: &str = "http://localhost:8080";
const RECENT_SIGN_IN_CODE: &str = "auth.recent_sign_in_required";

async fn login<S, B, E>(app: &S, identifier: &str, password: &str) -> (String, String)
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": password
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "login for {identifier} should succeed");
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    let refresh = common::extract_cookie(&resp, "drive-refresh").expect("refresh cookie");
    (access, refresh)
}

async fn get_me<S, B, E>(app: &S, access: &str, query: &str) -> Value
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::get()
        .uri(&format!("/api/v1/auth/me{query}"))
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "me should succeed");
    let body: Value = test::read_body_json(resp).await;
    body["data"].clone()
}

async fn insert_passkey(state: &PrimaryAppState, user_id: i64, label: &str) {
    let now = aster_drive::runtime::test_support::test_now();
    let credential_id = format!("{label}-credential");
    passkey::ActiveModel {
        user_id: Set(user_id),
        credential_id: Set(credential_id.clone()),
        user_handle: Set(uuid::Uuid::new_v4().to_string()),
        credential: Set(StoredPasskeyCredential(
            serde_json::json!({
                "cred_id": credential_id,
                "counter": 0,
                "transports": []
            })
            .to_string(),
        )),
        name: Set(format!("{label} passkey")),
        transports: Set(None),
        backup_eligible: Set(false),
        backed_up: Set(false),
        sign_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        last_used_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("passkey fixture should insert");
    assert!(
        passkey_repo::exists_for_user(state.writer_db(), user_id)
            .await
            .expect("passkey lookup should succeed")
    );
}

async fn enable_totp<S, B, E>(app: &S, access: &str) -> Vec<u8>
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "TOTP setup start should succeed");
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"]
        .as_str()
        .expect("setup flow token")
        .to_string();
    let secret = totp::decode_secret(body["data"]["secret"].as_str().expect("TOTP secret"))
        .expect("TOTP secret should decode");
    let code = totp::code_for_time(&secret, aster_drive::runtime::test_support::test_now())
        .expect("TOTP code should generate");
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "code": code,
            "name": "Reverify test"
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "TOTP setup finish should succeed");
    secret
}

#[actix_web::test]
async fn me_reports_the_reverify_method_by_factor_priority_and_password_policy() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let _admin =
        common::create_test_account(&state, "pwadmin", "pwadmin@example.com", "password123")
            .await
            .expect("admin account");
    let passkey_user =
        common::create_test_account(&state, "pwuser", "pwuser@example.com", "password123")
            .await
            .expect("passkey user");
    let provider_user =
        common::create_test_account(&state, "provider", "provider@example.com", "password123")
            .await
            .expect("provider user");
    let _bare_user =
        common::create_test_account(&state, "bareuser", "bareuser@example.com", "password123")
            .await
            .expect("bare user");

    let (admin_access, _) = login(&app, "pwadmin", "password123").await;
    let (passkey_access, _) = login(&app, "pwuser", "password123").await;
    let (provider_access, _) = login(&app, "provider", "password123").await;
    let (bare_access, _) = login(&app, "bareuser", "password123").await;

    let me = get_me(&app, &admin_access, "").await;
    assert_eq!(me["reverify_method"], "password");
    assert_eq!(me["session_status"], "authenticated");
    assert_eq!(me["must_change_password"], false);

    insert_passkey(&state, passkey_user.id, "pwuser").await;

    // Password sign-in enabled in the policy wins over the passkey.
    let me = get_me(&app, &passkey_access, "").await;
    assert_eq!(me["reverify_method"], "password");

    enable_totp(&app, &admin_access).await;
    let me = get_me(&app, &admin_access, "").await;
    assert_eq!(
        me["reverify_method"], "totp",
        "an active TOTP confirms on its own before the password"
    );

    let provider = crate::external_auth::oauth2::insert_external_auth_provider(
        &state,
        crate::external_auth::oauth2::external_auth_provider_model(
            "reverify-provider",
            "https://unused.invalid",
            true,
        ),
        Some(crate::external_auth::oauth2::TEST_CLIENT_SECRET),
    )
    .await;
    external_auth::insert_forge_identity(
        state.writer_db(),
        provider_user.id,
        provider.id,
        "https://idp.invalid",
        "reverify-subject",
        Some("provider@example.com"),
        None,
    )
    .await;

    state.runtime_config.apply(common::system_config_model(
        AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        "false",
    ));

    let me = get_me(&app, &passkey_access, "").await;
    assert_eq!(me["reverify_method"], "passkey");
    let me = get_me(&app, &provider_access, "").await;
    assert_eq!(me["reverify_method"], "provider_only");
    let me = get_me(&app, &bare_access, "").await;
    assert_eq!(me["reverify_method"], "unavailable");
    // The partial response carries the same session hints as the full one.
    let partial = get_me(&app, &provider_access, "?fields=session").await;
    assert_eq!(partial["reverify_method"], "provider_only");
    assert_eq!(partial["session_status"], "authenticated");
}

async fn reset_token_for<S, B, E>(
    state: &PrimaryAppState,
    app: &S,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
    email: &str,
) -> String
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/password/reset/request")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({ "email": email }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "reset request should be accepted");
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    common::extract_token_from_mail_message(
        &mailbox.last_message().expect("reset mail should be sent"),
        "/reset-password#token=",
    )
    .expect("reset link should carry a token")
}

#[actix_web::test]
async fn reset_session_reports_access_review_and_restricted_proofs_map_restriction() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let _ = register_and_login!(app);

    let token = reset_token_for(&state, &app, &mailbox, "test@example.com").await;
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/password/reset/confirm")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "token": token,
            "new_password": "newsecret123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "reset confirmation should succeed");
    let reset_access =
        common::extract_cookie(&resp, "drive-access").expect("reset session access cookie");

    let me = get_me(&app, &reset_access, "").await;
    assert_eq!(me["session_status"], "access_review_required");
    assert_eq!(me["must_change_password"], false);

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/sessions")
        .insert_header(("Cookie", common::access_cookie_header(&reset_access)))
        .to_request();
    let body = match test::try_call_service(&app, req).await {
        Ok(resp) => {
            assert_eq!(resp.status(), 403);
            test::read_body_json(resp).await
        }
        Err(error) => {
            let resp = error.error_response();
            assert_eq!(resp.status(), 403);
            let bytes = actix_web::body::to_bytes(resp.into_body())
                .await
                .expect("denied response body should read");
            serde_json::from_slice::<Value>(&bytes).expect("denied response should be json")
        }
    };
    assert_eq!(
        body["code"], "auth.access_review_pending",
        "a review-restricted session must answer the review code on gated routes: {body}"
    );

    let req = test::TestRequest::put()
        .uri("/api/v1/auth/password")
        .insert_header(("Cookie", common::access_cookie_header(&reset_access)))
        .insert_header(common::csrf_header_for(&reset_access))
        .set_json(serde_json::json!({
            "current_password": "newsecret123",
            "new_password": "anothersecret123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"], "auth.access_review_pending",
        "a review-restricted proof must answer the review code: {body}"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/access-review/finish")
        .insert_header(("Cookie", common::access_cookie_header(&reset_access)))
        .insert_header(common::csrf_header_for(&reset_access))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "access review should finish");
    let renewed = common::extract_cookie(&resp, "drive-access").expect("renewed access cookie");
    let me = get_me(&app, &renewed, "").await;
    assert_eq!(me["session_status"], "authenticated");
}

#[actix_web::test]
async fn password_change_restricted_session_is_refused_for_access_review_finish() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (admin_access, _) = register_and_login!(app);
    let forced = common::create_test_account(&state, "forced", "forced@example.com", "password123")
        .await
        .expect("forced password user");
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{}", forced.id))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "must_change_password": true }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "admin should force the password change");
    let (forced_access, _) = login(&app, "forced", "password123").await;

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/sessions")
        .insert_header(("Cookie", common::access_cookie_header(&forced_access)))
        .to_request();
    let body = match test::try_call_service(&app, req).await {
        Ok(resp) => {
            assert_eq!(resp.status(), 403);
            test::read_body_json(resp).await
        }
        Err(error) => {
            let resp = error.error_response();
            assert_eq!(resp.status(), 403);
            let bytes = actix_web::body::to_bytes(resp.into_body())
                .await
                .expect("denied response body should read");
            serde_json::from_slice::<Value>(&bytes).expect("denied response should be json")
        }
    };
    assert_eq!(
        body["code"], "auth.password_change_required",
        "a password-change-restricted session must answer the password-change code: {body}"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/access-review/finish")
        .insert_header(("Cookie", common::access_cookie_header(&forced_access)))
        .insert_header(common::csrf_header_for(&forced_access))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"], "auth.password_change_required",
        "a password-change-restricted proof must answer the password-change code: {body}"
    );
}

/// Moves the session's sign-in time past Forge's ten-minute recent window.
async fn age_session(state: &PrimaryAppState, access: &str) {
    let claims = local::test_support::verify_token(access, &state.config.auth.jwt_secret)
        .expect("access token should verify");
    let stale = aster_drive::runtime::test_support::test_now()
        .checked_sub_signed(chrono::Duration::seconds(601))
        .expect("test clock should stay representable");
    let db = state.writer_db();
    db.execute_raw(sea_orm::Statement::from_sql_and_values(
        db.get_database_backend(),
        "UPDATE aster_forge_auth_sessions SET signed_in_at = ? WHERE id = ?",
        [stale.into(), claims.sid.into()],
    ))
    .await
    .expect("session should age");
}

fn post_email_change(access: &str, email: &str) -> actix_http::Request {
    test::TestRequest::post()
        .uri("/api/v1/auth/email/change")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({ "new_email": email }))
        .to_request()
}

#[actix_web::test]
async fn me_shows_recent_window_and_reverify_confirms_stale_session() {
    let (state, _mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (access, _) = register_and_login!(app);
    let user_id = get_me(&app, &access, "").await["id"]
        .as_i64()
        .expect("user id");

    let fresh = get_me(&app, &access, "").await;
    let recent_until = fresh["recent_until"]
        .as_str()
        .expect("fresh session has a recent window");
    let now = fresh["now"].as_str().expect("me carries server time");
    assert!(
        chrono::DateTime::parse_from_rfc3339(recent_until).unwrap()
            > chrono::DateTime::parse_from_rfc3339(now).unwrap(),
        "recent_until should lie after now: {fresh}"
    );
    assert_eq!(fresh["session_status"], "authenticated");
    assert_eq!(fresh["email_change_pending"], false);
    assert!(fresh.get("pending_email").is_none());

    age_session(&state, &access).await;
    let stale = get_me(&app, &access, "").await;
    assert!(stale["recent_until"].is_null(), "{stale}");
    assert!(stale["now"].is_string());

    let resp = test::call_service(&app, post_email_change(&access, "fresh@example.org")).await;
    assert_eq!(resp.status(), 403, "an old sign-in must confirm first");
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], RECENT_SIGN_IN_CODE, "{body}");

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({ "password": "password123" }))
        .to_request();
    let confirmed = test::call_service(&app, req).await;
    assert_eq!(confirmed.status(), 200, "reverify should confirm");
    assert!(
        !confirmed.headers().contains_key("set-cookie"),
        "confirming in place sets no cookie"
    );

    let renewed = get_me(&app, &access, "").await;
    let renewed_until = renewed["recent_until"]
        .as_str()
        .expect("reverify renews the recent window");
    let renewed_now = renewed["now"].as_str().expect("me carries server time");
    assert!(
        chrono::DateTime::parse_from_rfc3339(renewed_until).unwrap()
            > chrono::DateTime::parse_from_rfc3339(renewed_now).unwrap(),
        "{renewed}"
    );

    let resp = test::call_service(&app, post_email_change(&access, "fresh@example.org")).await;
    assert_eq!(
        resp.status(),
        200,
        "the retry succeeds with the same session"
    );
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email_change_pending"], true);
    assert!(
        !body["data"].to_string().contains("fresh@example.org"),
        "the pending address itself stays hidden: {body}"
    );

    let admin = test::call_service(
        &app,
        test::TestRequest::get()
            .uri(&format!("/api/v1/admin/users/{user_id}"))
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request(),
    )
    .await;
    assert_eq!(admin.status(), 200);
    let admin_body: Value = test::read_body_json(admin).await;
    assert_eq!(admin_body["data"]["email_change_pending"], true);
    assert!(admin_body["data"].get("pending_email").is_none());

    let reverify_entries =
        common::forge_audit_entries_for_action(&state, AuditAction::UserReverify.as_str()).await;
    assert_eq!(reverify_entries.len(), 1);
    let details: Value = serde_json::from_str(
        reverify_entries[0]
            .details
            .as_deref()
            .expect("audit details"),
    )
    .expect("details json");
    assert_eq!(details["method"], "password");
}

#[actix_web::test]
async fn reverify_refuses_wrong_credentials_and_rejects_ambiguous_input() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (access, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(json!({ "password": "not-the-password" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.credentials_failed");

    for payload in [
        json!({}),
        json!({ "password": "password123", "code": "123456" }),
    ] {
        let req = test::TestRequest::post()
            .uri("/api/v1/auth/reverify")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(payload)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
    }

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(json!({ "password": "password123" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
}

#[actix_web::test]
async fn reverify_with_totp_code_confirms_and_password_alone_asks_for_code() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (access, _) = register_and_login!(app);
    let secret = enable_totp(&app, &access).await;
    age_session(&state, &access).await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(json!({ "password": "password123" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.mfa_factor_required", "{body}");

    let now = aster_drive::runtime::test_support::test_now();
    let next_now = now
        .checked_add_signed(chrono::Duration::seconds(30))
        .expect("test clock should stay representable");
    let next_code = totp::code_for_time(&secret, next_now).expect("next TOTP code");
    let wrong_first = if next_code.starts_with('0') { '1' } else { '0' };
    let wrong_code = format!("{wrong_first}{}", next_code.get(1..).unwrap_or(""));
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(json!({ "code": wrong_code }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.credentials_failed", "{body}");

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(json!({ "code": next_code }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "a TOTP code confirms the session");
    let me = get_me(&app, &access, "").await;
    assert!(me["recent_until"].is_string(), "{me}");
}

async fn start_registration_challenge<S, B, E>(
    app: &S,
    access: &str,
    name: &str,
) -> (String, CreationChallengeResponse)
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/register/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(json!({ "name": name }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let flow_id = body["data"]["flow_id"].as_str().unwrap().to_string();
    let mut challenge =
        serde_json::from_value::<CreationChallengeResponse>(body["data"]["public_key"].clone())
            .unwrap();
    let selection = challenge
        .public_key
        .authenticator_selection
        .as_mut()
        .expect("authenticator selection");
    selection.resident_key = Some(ResidentKeyRequirement::Discouraged);
    selection.require_resident_key = false;
    (flow_id, challenge)
}

async fn finish_registration<S, B, E>(
    app: &S,
    access: &str,
    flow_id: &str,
    credential: &Value,
) -> (actix_web::http::StatusCode, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/register/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(json!({ "flow_id": flow_id, "credential": credential }))
        .to_request();
    let resp = test::call_service(app, req).await;
    let status = resp.status();
    (status, test::read_body_json(resp).await)
}

async fn register_passkey<S, B, E>(app: &S, access: &str, name: &str) -> (SoftPasskey, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let (flow_id, challenge) = start_registration_challenge(app, access, name).await;
    let mut key = SoftPasskey::new(true);
    let credential = key
        .do_registration(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .expect("soft passkey registration");
    let credential = serde_json::to_value(credential).unwrap();
    let (status, body) = finish_registration(app, access, &flow_id, &credential).await;
    assert_eq!(status, 200, "{body}");
    (key, body["data"].clone())
}

async fn passkey_reverify<S, B, E>(
    app: &S,
    state: &PrimaryAppState,
    access: &str,
    key: &mut SoftPasskey,
    passkey_id: i64,
) -> ServiceResponse<B>
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify/passkey/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(json!({}))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let flow_id = body["data"]["flow_id"].as_str().unwrap().to_string();
    let mut challenge =
        serde_json::from_value::<RequestChallengeResponse>(body["data"]["public_key"].clone())
            .unwrap();
    let stored = passkey::Entity::find_by_id(passkey_id)
        .one(state.writer_db())
        .await
        .unwrap()
        .expect("stored passkey");
    let credential_id = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(stored.credential_id.as_bytes())
        .unwrap();
    let user_handle = uuid::Uuid::parse_str(&stored.user_handle).unwrap();
    challenge.public_key.allow_credentials = vec![AllowCredentials {
        type_: "public-key".to_string(),
        id: credential_id,
        transports: None,
    }];
    let mut credential = key
        .do_authentication(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .expect("soft passkey assertion");
    credential.response.user_handle = Some(user_handle.as_bytes().to_vec());
    let credential = serde_json::to_value(credential).unwrap();
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/reverify/passkey/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(json!({ "flow_id": flow_id, "credential": credential }))
        .to_request();
    test::call_service(app, req).await
}

#[actix_web::test]
async fn passkey_registration_requires_recent_sign_in_and_passkey_reverify_confirms() {
    let state = common::setup_with_memory_cache().await;
    common::configure_test_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (access, _) = register_and_login!(app);
    let (mut own_key, own_passkey) = register_passkey(&app, &access, "Laptop").await;
    let own_id = own_passkey["id"].as_i64().expect("own passkey id");
    let (mut foreign_key, foreign_passkey) = {
        let _other =
            common::create_test_account(&state, "other", "other@example.com", "password123")
                .await
                .expect("other account");
        let (other_access, _) = login(&app, "other", "password123").await;
        register_passkey(&app, &other_access, "Phone").await
    };
    let foreign_id = foreign_passkey["id"].as_i64().expect("foreign passkey id");

    age_session(&state, &access).await;
    let (flow_id, challenge) = start_registration_challenge(&app, &access, "Stale").await;
    let mut stale_key = SoftPasskey::new(true);
    let credential = stale_key
        .do_registration(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .unwrap();
    let credential = serde_json::to_value(credential).unwrap();
    let (status, body) = finish_registration(&app, &access, &flow_id, &credential).await;
    assert_eq!(
        status, 403,
        "a stale session cannot register a passkey: {body}"
    );
    assert_eq!(body["code"], RECENT_SIGN_IN_CODE);

    let foreign = passkey_reverify(&app, &state, &access, &mut foreign_key, foreign_id).await;
    assert_eq!(
        foreign.status(),
        401,
        "another account's passkey is refused"
    );
    let foreign_body: Value = test::read_body_json(foreign).await;
    assert_eq!(foreign_body["code"], "auth.credentials_failed");

    let confirmed = passkey_reverify(&app, &state, &access, &mut own_key, own_id).await;
    assert_eq!(confirmed.status(), 200);
    assert!(
        !confirmed.headers().contains_key("set-cookie"),
        "confirming with a passkey sets no cookie"
    );

    let (flow_id, challenge) = start_registration_challenge(&app, &access, "Fresh").await;
    let mut fresh_key = SoftPasskey::new(true);
    let credential = fresh_key
        .do_registration(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .unwrap();
    let credential = serde_json::to_value(credential).unwrap();
    let (status, body) = finish_registration(&app, &access, &flow_id, &credential).await;
    assert_eq!(
        status, 200,
        "registration succeeds after confirming: {body}"
    );
}

#[actix_web::test]
async fn passkey_login_audits_a_signature_counter_regression_once() {
    let state = common::setup_with_memory_cache().await;
    common::configure_test_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (access, _) = register_and_login!(app);
    let (mut softpasskey, passkey) = register_passkey(&app, &access, "Laptop").await;
    let user_id = get_me(&app, &access, "").await["id"].as_i64().unwrap();
    let passkey_id = passkey["id"].as_i64().unwrap();
    let stored = passkey_repo::find_by_id_for_user(state.writer_db(), passkey_id, user_id)
        .await
        .unwrap()
        .unwrap();

    // First login advances the authenticator's counter 0 -> 1 and the stored credential follows.
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/login/start")
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let flow_id = body["data"]["flow_id"].as_str().unwrap().to_string();
    let mut challenge =
        serde_json::from_value::<RequestChallengeResponse>(body["data"]["public_key"].clone())
            .unwrap();
    challenge.public_key.allow_credentials = vec![AllowCredentials {
        type_: "public-key".to_string(),
        id: base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(stored.credential_id.as_bytes())
            .unwrap(),
        transports: None,
    }];
    let mut credential = softpasskey
        .do_authentication(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .unwrap();
    credential.response.user_handle = Some(
        uuid::Uuid::parse_str(&stored.user_handle)
            .unwrap()
            .as_bytes()
            .to_vec(),
    );
    let credential = serde_json::to_value(credential).unwrap();
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/login/finish")
        .insert_header(("User-Agent", "AsterDrive Passkey Test/1.0"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({ "flow_id": flow_id, "credential": credential }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    // A cloned credential: the stored counter jumps ahead of the authenticator's next assertion.
    let after = passkey_repo::find_by_id_for_user(state.writer_db(), passkey_id, user_id)
        .await
        .unwrap()
        .unwrap();
    let mut credential_json: Value = serde_json::from_str(&after.credential.0).unwrap();
    credential_json["cred"]["counter"] = serde_json::json!(3);
    passkey::ActiveModel {
        id: Set(passkey_id),
        credential: Set(StoredPasskeyCredential(
            serde_json::to_string(&credential_json).unwrap(),
        )),
        sign_count: Set(3),
        ..Default::default()
    }
    .update(state.writer_db())
    .await
    .unwrap();

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/login/start")
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(json!({}))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let body: Value = test::read_body_json(resp).await;
    let flow_id = body["data"]["flow_id"].as_str().unwrap().to_string();
    let mut challenge =
        serde_json::from_value::<RequestChallengeResponse>(body["data"]["public_key"].clone())
            .unwrap();
    challenge.public_key.allow_credentials = vec![AllowCredentials {
        type_: "public-key".to_string(),
        id: base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(after.credential_id.as_bytes())
            .unwrap(),
        transports: None,
    }];
    let mut credential = softpasskey
        .do_authentication(Url::parse(TEST_BROWSER_ORIGIN).unwrap(), challenge)
        .unwrap();
    credential.response.user_handle = Some(
        uuid::Uuid::parse_str(&after.user_handle)
            .unwrap()
            .as_bytes()
            .to_vec(),
    );
    let credential = serde_json::to_value(credential).unwrap();
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/passkeys/login/finish")
        .insert_header(("User-Agent", "AsterDrive Passkey Test/1.0"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({ "flow_id": flow_id, "credential": credential }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 401);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.credentials_failed");

    let entries = common::forge_audit_entries_for_action(
        &state,
        AuditAction::UserPasskeyCounterRegression.as_str(),
    )
    .await;
    assert_eq!(entries.len(), 1, "the regression is audited once");
    assert_eq!(entries[0].entity_type.as_str(), "passkey");
    assert_eq!(entries[0].entity_id, Some(passkey_id));
    assert_eq!(entries[0].entity_name.as_deref(), Some("Laptop"));
    let details: Value =
        serde_json::from_str(entries[0].details.as_deref().expect("audit details")).unwrap();
    assert_eq!(details["sign_count"], 3);
    assert_eq!(details["passkey_id"], passkey_id);
    assert!(entries[0].ip_address.is_some());
}
