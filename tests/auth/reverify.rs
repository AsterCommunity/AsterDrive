//! `/auth/me` session hints: the factor that confirms the account in place and a due access
//! review, plus the restriction-specific errors of refused session proofs.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};

use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::test;
use aster_drive::config::auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY;
use aster_drive::db::repository::{external_auth_provider_repo, passkey_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::mfa::totp;
use aster_drive_model::entities::passkey;
use aster_drive_model::types::StoredPasskeyCredential;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, Set};
use serde_json::Value;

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

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture stamps a passkey row with the current wall clock"
)]
async fn insert_passkey(state: &PrimaryAppState, user_id: i64, label: &str) {
    let now = Utc::now();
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

#[expect(
    clippy::disallowed_methods,
    reason = "TOTP codes must match the server's current time step; the test computes them from the wall clock"
)]
async fn enable_totp<S, B, E>(app: &S, access: &str)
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
    let code = totp::code_for_time(&secret, Utc::now()).expect("TOTP code should generate");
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
    assert_eq!(me["access_review_required"], false);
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

    let provider = external_auth_provider_repo::create(
        state.writer_db(),
        crate::external_auth::oauth2::external_auth_provider_model(
            "reverify-provider",
            "https://unused.invalid",
            true,
        ),
    )
    .await
    .expect("provider fixture");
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
    assert_eq!(partial["access_review_required"], false);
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
    assert_eq!(me["access_review_required"], true);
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
    assert_eq!(me["access_review_required"], false);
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
