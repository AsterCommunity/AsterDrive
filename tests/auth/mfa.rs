use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

use actix_web::{body::MessageBody, http::StatusCode, test};
use aster_drive::config::{auth_runtime, mail};
use aster_drive::services::auth::mfa::totp;
use aster_drive_model::entities::{mfa_factor, mfa_totp_used_step};
use aster_drive_model::types::AuditAction;
use chrono::Duration;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};
use serde_json::Value;
use std::{any::Any, sync::Arc};

/// A relay's permanent refusal (550), as Forge's SMTP sender reports it.
fn refused_delivery() -> aster_forge_mail::MailDeliveryError {
    aster_forge_mail::MailDeliveryError::Smtp(
        aster_forge_mail::SmtpFailure::refused(550).expect("550 is a permanent reply"),
    )
}

#[derive(Default)]
struct FailingMailSender;

#[async_trait::async_trait]
impl aster_forge_mail::MailSender for FailingMailSender {
    async fn send(
        &self,
        _message: aster_forge_mail::MailMessage,
    ) -> aster_forge_mail::MailSendResult<()> {
        Err(refused_delivery())
    }

    fn send_timeout(&self) -> aster_forge_mail::MailSendTimeout {
        aster_forge_mail::MailSendTimeout::DEFAULT
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

async fn register_user<S, B, E>(app: &S, username: &str, email: &str, password: &str)
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    common::setup_test_account_via_api(app, username, email, password).await;
}

async fn login_raw<S, B, E>(
    app: &S,
    identifier: &str,
    password: &str,
) -> actix_web::dev::ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": password
        }))
        .to_request();
    test::call_service(app, req).await
}

async fn enable_totp<S, B, E>(app: &S, access: &str) -> (i64, String, Vec<String>)
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .to_request();
    let resp = test::call_service(app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let secret = body["data"]["secret"].as_str().unwrap().to_string();
    let code = totp_code(&secret);

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/finish")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "code": code,
            "name": "Phone"
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
    let factor_id = body["data"]["factor"]["id"].as_i64().unwrap();
    let recovery_codes = body["data"]["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    (factor_id, secret, recovery_codes)
}

async fn verify_mfa<S, B, E>(
    app: &S,
    flow_token: &str,
    method: &str,
    code: &str,
) -> actix_web::dev::ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/verify")
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "method": method,
            "code": code
        }))
        .to_request();
    test::call_service(app, req).await
}

async fn send_email_code<S, B, E>(app: &S, flow_token: &str) -> actix_web::dev::ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/challenge/email-code/send")
        .set_json(serde_json::json!({
            "flow_token": flow_token
        }))
        .to_request();
    test::call_service(app, req).await
}

fn apply_email_code_login_config(
    state: &aster_drive::runtime::PrimaryAppState,
    allow_totp_fallback: bool,
) {
    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
        "true",
    ));
    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
        if allow_totp_fallback { "true" } else { "false" },
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_NAME_KEY,
        "Aster Test",
    ));
}

fn apply_mail_config(state: &aster_drive::runtime::PrimaryAppState) {
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.com",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_NAME_KEY,
        "Aster Test",
    ));
}

fn extract_email_code(content: &str) -> Option<String> {
    let mut current = String::new();
    for ch in content.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
            if current.len() == 8 {
                return Some(current);
            }
        } else {
            current.clear();
        }
    }
    None
}

fn extract_email_code_from_message(message: &aster_forge_mail::MailMessage) -> String {
    extract_email_code(&message.text_body)
        .or_else(|| extract_email_code(&message.html_body))
        .expect("email MFA message should contain an 8 digit code")
}

fn totp_code(secret: &str) -> String {
    let secret_bytes = totp::decode_secret(secret).unwrap();
    totp::code_for_time(&secret_bytes, SystemClock.now()).unwrap()
}

fn different_email_code(code: &str) -> String {
    let mut bytes = code.as_bytes().to_vec();
    bytes[0] = if bytes[0] == b'0' { b'1' } else { b'0' };
    String::from_utf8(bytes).unwrap()
}

async fn find_mfa_flow_by_token(
    db: &sea_orm::DatabaseConnection,
    flow_token: &str,
) -> aster_drive_model::entities::mfa_login_flow::Model {
    let flow_hash = aster_forge_crypto::sha256_hex(flow_token.as_bytes());
    aster_drive_model::entities::mfa_login_flow::Entity::find()
        .filter(aster_drive_model::entities::mfa_login_flow::Column::FlowTokenHash.eq(flow_hash))
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

async fn audit_entries(
    store: &aster_forge_audit::AuditLogStore,
    action: AuditAction,
) -> Vec<aster_forge_audit::AuditLogEntry> {
    {
        let mut entries: Vec<_> = common::audit_entries(store, None)
            .await
            .into_iter()
            .filter(|entry| entry.action == AsRef::<str>::as_ref(&(action)))
            .collect();
        entries.sort_by_key(|entry| entry.id);
        entries
    }
}

async fn audit_count(store: &aster_forge_audit::AuditLogStore, action: AuditAction) -> u64 {
    common::audit_entries(store, None)
        .await
        .into_iter()
        .filter(|entry| entry.action == AsRef::<str>::as_ref(&(action)))
        .count() as u64
}

async fn account_budget(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    purpose: &str,
) -> aster_drive_model::entities::mfa_attempt_budget::Model {
    aster_drive_model::entities::mfa_attempt_budget::Entity::find_by_id((
        user_id,
        purpose.to_string(),
    ))
    .one(db)
    .await
    .unwrap()
    .unwrap()
}

#[actix_web::test]
async fn mfa_account_login_budget_survives_new_flows_and_recovers_after_cooldown() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "accountbudget",
        "accountbudget@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "accountbudget", "password123");
    let (_, _, recovery) = enable_totp(&app, &access).await;
    let mut user_id = 0;
    for index in 0..5 {
        let response = login_raw(&app, "accountbudget", "password123").await;
        let body: Value = test::read_body_json(response).await;
        let token = body["data"]["flow_token"].as_str().unwrap();
        user_id = find_mfa_flow_by_token(&db, token).await.user_id;
        let response = verify_mfa(&app, token, "totp", "invalid").await;
        let body: Value = test::read_body_json(response).await;
        assert_eq!(
            body["code"],
            match index {
                4 => "auth.mfa_attempts_exceeded",
                _ => "auth.mfa_code_invalid",
            }
        );
    }
    let blocked = account_budget(&db, user_id, "login").await;
    assert_eq!(blocked.failure_count, 5);
    let response = login_raw(&app, "accountbudget", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let token = body["data"]["flow_token"].as_str().unwrap();
    let response = verify_mfa(&app, token, "recovery_code", &recovery[0]).await;
    let body: Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "auth.mfa_attempts_exceeded");
    assert_eq!(
        account_budget(&db, user_id, "login").await,
        blocked,
        "denied requests never extend or write the cooldown"
    );

    let mut expired = blocked.into_active_model();
    expired.blocked_until = Set(Some(SystemClock.now() - Duration::seconds(1)));
    expired.update(&db).await.unwrap();
    let response = verify_mfa(&app, token, "recovery_code", &recovery[0]).await;
    let status = response.status();
    let body: Value = test::read_body_json(response).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
    assert_eq!(account_budget(&db, user_id, "login").await.failure_count, 0);
}

#[actix_web::test]
async fn mfa_sensitive_budget_is_shared_by_actions_but_independent_of_login() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "sensitivebudget",
        "sensitivebudget@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "sensitivebudget", "password123");
    let (factor_id, _, recovery) = enable_totp(&app, &access).await;
    let response = login_raw(&app, "sensitivebudget", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let flow = body["data"]["flow_token"].as_str().unwrap();
    let user_id = find_mfa_flow_by_token(&db, flow).await.user_id;
    for index in 0..5 {
        let request = match index % 2 {
            0 => test::TestRequest::delete().uri(&format!("/api/v1/auth/mfa/factors/{factor_id}")),
            _ => test::TestRequest::post().uri("/api/v1/auth/mfa/recovery-codes/regenerate"),
        }
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({"code":"invalid"}))
        .to_request();
        let response = test::call_service(&app, request).await;
        let body: Value = test::read_body_json(response).await;
        assert_eq!(
            body["code"],
            match index {
                4 => "auth.mfa_attempts_exceeded",
                _ => "auth.mfa_code_invalid",
            }
        );
    }
    let blocked = account_budget(&db, user_id, "sensitive").await;
    let response = verify_mfa(&app, flow, "recovery_code", &recovery[0]).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "sensitive lockout must not block login recovery"
    );
    let request = test::TestRequest::delete()
        .uri(&format!("/api/v1/auth/mfa/factors/{factor_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({"code":recovery[1]}))
        .to_request();
    let response = test::call_service(&app, request).await;
    let body: Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "auth.mfa_attempts_exceeded");
    assert_eq!(account_budget(&db, user_id, "sensitive").await, blocked);
    let mut expired = blocked.into_active_model();
    expired.blocked_until = Set(Some(SystemClock.now() - Duration::seconds(1)));
    expired.update(&db).await.unwrap();
    let request = test::TestRequest::delete()
        .uri(&format!("/api/v1/auth/mfa/factors/{factor_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({"code":recovery[1]}))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        account_budget(&db, user_id, "sensitive")
            .await
            .failure_count,
        0
    );
}

#[actix_web::test]
async fn mfa_email_send_cooldown_is_account_scoped_and_serializes_parallel_flows() {
    let mut state = common::setup_with_pool_size(4).await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    apply_email_code_login_config(&state, false);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "parallelmail",
        "parallelmail@example.com",
        "password123",
    )
    .await;
    let response = login_raw(&app, "parallelmail", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let first = body["data"]["flow_token"].as_str().unwrap().to_string();
    let response = login_raw(&app, "parallelmail", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let second = body["data"]["flow_token"].as_str().unwrap().to_string();
    let (a, b) = futures::join!(
        send_email_code(&app, &first),
        send_email_code(&app, &second)
    );
    let statuses = [a.status(), b.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        1
    );
    let sender = aster_forge_mail::memory_sender_ref(&mail_sender).unwrap();
    // Registration mail, if present, is irrelevant: only one MFA code was sent.
    let user_id = find_mfa_flow_by_token(&db, &first).await.user_id;
    let active = aster_drive_model::entities::mfa_email_code::Entity::find()
        .filter(aster_drive_model::entities::mfa_email_code::Column::UserId.eq(user_id))
        .filter(aster_drive_model::entities::mfa_email_code::Column::ConsumedAt.is_null())
        .all(&db)
        .await
        .unwrap();
    assert_eq!(active.len(), 1);
    let code = extract_email_code_from_message(&sender.last_message().unwrap());
    let token = match active[0].flow_id == find_mfa_flow_by_token(&db, &first).await.id {
        true => &first,
        false => &second,
    };
    assert_eq!(
        verify_mfa(&app, token, "email_code", &code).await.status(),
        StatusCode::OK
    );
    let response = send_email_code(
        &app,
        match token == &first {
            true => &second,
            false => &first,
        },
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "consuming the code must not reset account resend cooling"
    );
}

#[actix_web::test]
async fn mfa_account_budget_parallel_new_flows_cannot_multiply_attempts() {
    let mut state = common::setup_with_pool_size(4).await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "parallelbudget",
        "parallelbudget@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "parallelbudget", "password123");
    enable_totp(&app, &access).await;
    let mut flows = Vec::new();
    for _ in 0..8 {
        let response = login_raw(&app, "parallelbudget", "password123").await;
        let body: Value = test::read_body_json(response).await;
        flows.push(body["data"]["flow_token"].as_str().unwrap().to_string());
    }
    let user_id = find_mfa_flow_by_token(&db, &flows[0]).await.user_id;
    let audit = aster_drive::services::ops::audit::AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let outcomes = futures::future::join_all(flows.iter().map(|flow| {
        aster_drive::services::auth::mfa::verify_challenge(
            &state,
            flow,
            aster_drive_model::types::MfaMethod::Totp,
            "invalid",
            &audit,
            None,
        )
    }))
    .await;
    let failures = outcomes
        .iter()
        .filter(|outcome| match outcome {
            Err(error) => {
                error.api_error_code()
                    == aster_drive::api::api_error_code::ApiErrorCode::AuthMfaCodeInvalid
            }
            Ok(_) => false,
        })
        .count();
    assert_eq!(
        failures, 4,
        "only four failures precede exhaustion of the fifth account attempt"
    );
    assert!(outcomes.into_iter().all(|outcome| outcome.is_err()));
    let budget = account_budget(&db, user_id, "login").await;
    assert_eq!(budget.failure_count, 5);
    assert!(budget.blocked_until.unwrap() > SystemClock.now());
}

#[actix_web::test]
async fn mfa_account_budget_window_expires_and_success_resets_only_its_scope() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "windowbudget",
        "windowbudget@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "windowbudget", "password123");
    let (_, _, recovery) = enable_totp(&app, &access).await;
    let response = login_raw(&app, "windowbudget", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let user_id = find_mfa_flow_by_token(&db, &token).await.user_id;
    assert_eq!(
        verify_mfa(&app, &token, "totp", "invalid").await.status(),
        StatusCode::UNAUTHORIZED
    );
    let row = account_budget(&db, user_id, "login").await;
    let mut old_window = row.into_active_model();
    old_window.failure_count = Set(4);
    old_window.window_started_at = Set(SystemClock.now() - Duration::minutes(16));
    old_window.update(&db).await.unwrap();
    assert_eq!(
        verify_mfa(&app, &token, "totp", "invalid").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(account_budget(&db, user_id, "login").await.failure_count, 1);
    let request = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({"code":"invalid"}))
        .to_request();
    assert_eq!(
        test::call_service(&app, request).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        verify_mfa(&app, &token, "recovery_code", &recovery[0])
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(account_budget(&db, user_id, "login").await.failure_count, 0);
    assert_eq!(
        account_budget(&db, user_id, "sensitive")
            .await
            .failure_count,
        1
    );
}

#[actix_web::test]
async fn mfa_sensitive_budget_parallel_actions_share_the_last_attempt() {
    use aster_drive::services::auth::mfa::{self, MfaSensitiveActionRequest};
    let mut state = common::setup_with_pool_size(4).await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "parsenbudget",
        "parsenbudget@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "parsenbudget", "password123");
    let (factor_id, _, _) = enable_totp(&app, &access).await;
    let user =
        aster_drive::db::repository::user_repo::find_by_username(state.writer_db(), "parsenbudget")
            .await
            .unwrap()
            .unwrap();
    let audit = aster_drive::services::ops::audit::AuditContext {
        user_id: user.id,
        ip_address: None,
        user_agent: None,
    };
    for _ in 0..4 {
        assert!(
            mfa::delete_factor(
                &state,
                user.id,
                factor_id,
                MfaSensitiveActionRequest {
                    code: Some("invalid".to_string())
                },
                &audit
            )
            .await
            .is_err()
        );
    }
    let (deleted, regenerated) = futures::join!(
        mfa::delete_factor(
            &state,
            user.id,
            factor_id,
            MfaSensitiveActionRequest {
                code: Some("invalid".to_string())
            },
            &audit
        ),
        mfa::regenerate_recovery_codes(
            &state,
            user.id,
            MfaSensitiveActionRequest {
                code: Some("invalid".to_string())
            },
            &audit
        ),
    );
    assert!(deleted.is_err() && regenerated.is_err());
    assert_eq!(
        account_budget(state.writer_db(), user.id, "sensitive")
            .await
            .failure_count,
        5
    );
    assert!(
        mfa_factor::Entity::find_by_id(factor_id)
            .one(state.writer_db())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn test_password_login_without_mfa_still_sets_cookies() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "plainuser", "plain@example.com", "password123").await;

    let resp = login_raw(&app, "plainuser", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");
}

#[tokio::test]
async fn test_email_code_login_requires_auth_toggle_and_mail_configuration() {
    let state = common::setup().await;
    apply_mail_config(&state);
    let app = create_test_app!(state);
    register_user(&app, "defaultoff", "defaultoff@example.com", "password123").await;

    let resp = login_raw(&app, "defaultoff", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");

    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
        "true",
    ));
    let app = create_test_app!(state);
    register_user(&app, "nomailmfa", "nomailmfa@example.com", "password123").await;

    let resp = login_raw(&app, "nomailmfa", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");
}

#[tokio::test]
async fn test_email_code_login_requires_verified_email() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (admin_access, _) = register_and_login!(app);
    let user_id = admin_create_user!(
        app,
        &admin_access,
        "unverifiedmfa",
        "unverifiedmfa@example.com",
        "password123"
    );

    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{user_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "email_verified": false }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    apply_email_code_login_config(&state, false);
    let resp = login_raw(&app, "unverifiedmfa", "password123").await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.credentials_failed");
    assert_eq!(body["msg"], "Invalid Credentials");
}

#[tokio::test]
async fn test_email_code_send_rejects_missing_invalid_and_unavailable_flows() {
    let state = common::setup().await;
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "emailunavailable",
        "emailunavailable@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "emailunavailable", "password123");
    let _ = enable_totp(&app, &access).await;

    apply_email_code_login_config(&state, false);

    let resp = send_email_code(&app, "   ").await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_flow_invalid");

    let resp = send_email_code(&app, "not-a-real-flow").await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_flow_invalid");

    let resp = login_raw(&app, "emailunavailable", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["methods"],
        serde_json::json!(["totp", "recovery_code"])
    );
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = send_email_code(&app, &flow_token).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_factor_required");

    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    assert!(memory_sender.messages().is_empty());
}

#[tokio::test]
async fn test_email_code_login_send_and_verify_sets_cookies() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(&app, "emailmfa", "emailmfa@example.com", "password123").await;

    let resp = login_raw(&app, "emailmfa", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    assert_eq!(body["data"]["methods"], serde_json::json!(["email_code"]));
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = send_email_code(&app, &flow_token).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
    let expires_in = body["data"]["expires_in"].as_u64().unwrap();
    assert!(expires_in <= 300, "{body:#?}");
    assert!(expires_in > 0, "{body:#?}");
    assert_eq!(body["data"]["resend_after"], 60);

    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let messages = memory_sender.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].to.address, "emailmfa@example.com");
    assert!(
        !messages[0].text_body.contains("10 minutes"),
        "{:#?}",
        messages[0]
    );
    assert!(
        !messages[0].html_body.contains("10 minutes"),
        "{:#?}",
        messages[0]
    );
    let code = extract_email_code_from_message(&messages[0]);
    assert_eq!(code.len(), 8);
    assert!(code.chars().all(|ch| ch.is_ascii_digit()));

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.mfa_flow_invalid");
}

#[tokio::test]
async fn test_email_code_send_records_mail_delivery_and_security_audits() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let db = state.writer_db().clone();
    let audit_logs = state.forge_stores.audit_logs.clone();
    let app = create_test_app!(state.clone());
    register_user(&app, "emailaudit", "emailaudit@example.com", "password123").await;

    let resp = login_raw(&app, "emailaudit", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = send_email_code(&app, &flow_token).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");

    let flow = find_mfa_flow_by_token(&db, &flow_token).await;
    aster_drive::services::ops::audit::flush(&state)
        .await
        .unwrap();
    let mail_entries = audit_entries(&audit_logs, AuditAction::MailSend).await;
    assert_eq!(mail_entries.len(), 1);
    let mail_entry = &mail_entries[0];
    assert_eq!(mail_entry.user_id, flow.user_id);
    assert_eq!(mail_entry.entity_type, "mail");
    assert_eq!(mail_entry.entity_id, None);
    let details: Value = serde_json::from_str(mail_entry.details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "emailaudit@example.com");
    assert_eq!(details["template_code"], "login_email_code");
    assert_eq!(details["to_name"], "emailaudit");
    assert!(details.get("outbox_id").is_none());
    assert!(details.get("attempt_count").is_none());
    assert!(details.get("error").is_none());

    let security_entries = audit_entries(&audit_logs, AuditAction::UserMfaEmailCodeSend).await;
    assert_eq!(security_entries.len(), 1);
    assert_eq!(security_entries[0].user_id, flow.user_id);
    assert_eq!(security_entries[0].entity_type, "mfa_factor");
    assert_eq!(security_entries[0].entity_id, Some(flow.id));
}

#[tokio::test]
async fn test_email_code_verify_requires_prior_send_without_consuming_flow() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "emailrequired",
        "emailrequired@example.com",
        "password123",
    )
    .await;

    let resp = login_raw(&app, "emailrequired", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = verify_mfa(&app, &flow_token, "email_code", "12345678").await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_email_code_required");

    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let code = extract_email_code_from_message(&memory_sender.last_message().unwrap());

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
}

#[tokio::test]
async fn test_email_code_wrong_code_keeps_code_available_until_attempt_limit() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(&app, "emailwrong", "emailwrong@example.com", "password123").await;

    let resp = login_raw(&app, "emailwrong", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let code = extract_email_code_from_message(&memory_sender.last_message().unwrap());
    let wrong_code = different_email_code(&code);

    let resp = verify_mfa(&app, &flow_token, "email_code", &wrong_code).await;
    let status = resp.status();
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
}

#[tokio::test]
async fn test_email_code_rotation_rejects_old_code_and_keeps_new_code_available() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    apply_email_code_login_config(&state, false);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "emailrotate",
        "emailrotate@example.com",
        "password123",
    )
    .await;

    let resp = login_raw(&app, "emailrotate", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let old_code = extract_email_code_from_message(&memory_sender.last_message().unwrap());

    let flow = find_mfa_flow_by_token(&db, &flow_token).await;
    let current = aster_drive_model::entities::mfa_email_code::Entity::find()
        .filter(aster_drive_model::entities::mfa_email_code::Column::FlowId.eq(flow.id))
        .filter(aster_drive_model::entities::mfa_email_code::Column::ConsumedAt.is_null())
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut active = current.into_active_model();
    active.created_at = Set(SystemClock.now() - Duration::minutes(10));
    active.update(&db).await.unwrap();
    let mut reservation = aster_drive_model::entities::mfa_attempt_budget::Entity::find_by_id((
        flow.user_id,
        "email_send".to_string(),
    ))
    .one(&db)
    .await
    .unwrap()
    .unwrap()
    .into_active_model();
    reservation.blocked_until = Set(Some(SystemClock.now() - Duration::seconds(1)));
    reservation.update(&db).await.unwrap();

    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let new_code = extract_email_code_from_message(&memory_sender.last_message().unwrap());
    assert_ne!(old_code, new_code);

    let resp = verify_mfa(&app, &flow_token, "email_code", &old_code).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    let resp = verify_mfa(&app, &flow_token, "email_code", &new_code).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_concurrent_email_code_verification_has_one_winner() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    apply_email_code_login_config(&state, false);
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "emailconcurrent",
        "emailconcurrent@example.com",
        "password123",
    )
    .await;

    let resp = login_raw(&app, "emailconcurrent", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let code = extract_email_code_from_message(&memory_sender.last_message().unwrap());

    let (first, second) = tokio::join!(
        verify_mfa(&app, &flow_token, "email_code", &code),
        verify_mfa(&app, &flow_token, "email_code", &code),
    );
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::UNAUTHORIZED)
            .count(),
        1
    );
}

#[tokio::test]
async fn test_email_code_wrong_attempt_limit_consumes_flow() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "emailattempts",
        "emailattempts@example.com",
        "password123",
    )
    .await;

    let resp = login_raw(&app, "emailattempts", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let code = extract_email_code_from_message(&memory_sender.last_message().unwrap());
    let wrong_code = different_email_code(&code);

    for index in 0..5 {
        let resp = verify_mfa(&app, &flow_token, "email_code", &wrong_code).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
        if index < 4 {
            assert_eq!(body["code"], "auth.mfa_code_invalid");
        } else {
            assert_eq!(body["code"], "auth.mfa_attempts_exceeded");
        }
    }

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_flow_invalid");
}

#[tokio::test]
async fn test_email_code_resend_is_rate_limited() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let app = create_test_app!(state);
    register_user(&app, "cooldown", "cooldown@example.com", "password123").await;

    let resp = login_raw(&app, "cooldown", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = send_email_code(&app, &flow_token).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body:#?}");
    assert_eq!(body["code"], "rate_limited");
    assert_eq!(body["error"]["retryable"], true);
}

#[tokio::test]
async fn test_expired_email_code_returns_email_code_expired_code() {
    let state = common::setup().await;
    apply_email_code_login_config(&state, false);
    let db = state.writer_db().clone();
    let mail_sender = state.mail_sender.clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "expiredemail",
        "expiredemail@example.com",
        "password123",
    )
    .await;

    let resp = login_raw(&app, "expiredemail", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = send_email_code(&app, &flow_token).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let memory_sender = aster_forge_mail::memory_sender_ref(&mail_sender)
        .expect("memory mail sender should be available in tests");
    let code = extract_email_code_from_message(&memory_sender.last_message().unwrap());
    let flow = find_mfa_flow_by_token(&db, &flow_token).await;
    let code_row = aster_drive_model::entities::mfa_email_code::Entity::find()
        .filter(aster_drive_model::entities::mfa_email_code::Column::FlowId.eq(flow.id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let code_row_id = code_row.id;
    let mut active = code_row.into_active_model();
    active.expires_at = Set(SystemClock.now() - Duration::seconds(1));
    active.update(&db).await.unwrap();

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_email_code_expired");

    let consumed_row = aster_drive_model::entities::mfa_email_code::Entity::find_by_id(code_row_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(consumed_row.consumed_at.is_some());

    let resp = verify_mfa(&app, &flow_token, "email_code", &code).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_email_code_required");
}

#[tokio::test]
async fn test_email_code_delivery_failure_consumes_created_code() {
    let mut state = common::setup().await;
    apply_email_code_login_config(&state, false);
    state.mail_sender = Arc::new(FailingMailSender);
    let db = state.writer_db().clone();
    let audit_logs = state.forge_stores.audit_logs.clone();
    let app = create_test_app!(state.clone());
    register_user(&app, "emailfail", "emailfail@example.com", "password123").await;

    let resp = login_raw(&app, "emailfail", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let resp = send_email_code(&app, &flow_token).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body:#?}");
    assert_eq!(body["code"], "mail.delivery_failed");

    let flow = find_mfa_flow_by_token(&db, &flow_token).await;
    let code_row = aster_drive_model::entities::mfa_email_code::Entity::find()
        .filter(aster_drive_model::entities::mfa_email_code::Column::FlowId.eq(flow.id))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(code_row.consumed_at.is_some());

    aster_drive::services::ops::audit::flush(&state)
        .await
        .unwrap();
    let failed_entries = audit_entries(&audit_logs, AuditAction::MailDeliveryFailed).await;
    assert_eq!(failed_entries.len(), 1);
    let details: Value =
        serde_json::from_str(failed_entries[0].details.as_deref().unwrap()).unwrap();
    assert_eq!(details["to_address"], "emailfail@example.com");
    assert_eq!(details["template_code"], "login_email_code");
    assert_eq!(
        details["error"],
        aster_drive::errors::AsterError::from(refused_delivery()).to_string()
    );
    assert_eq!(audit_count(&audit_logs, AuditAction::MailSend).await, 0);
    assert_eq!(
        audit_count(&audit_logs, AuditAction::UserMfaEmailCodeSend).await,
        0
    );
}

#[tokio::test]
async fn test_password_login_requires_mfa_without_setting_cookies_then_totp_completes() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "mfauser", "mfa@example.com", "password123").await;
    let (access, _) = login_user!(app, "mfauser", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "mfauser", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_none());
    assert!(common::extract_cookie(&resp, "aster_csrf").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    assert_eq!(body["data"]["methods"][0], "totp");

    let code = totp_code(&secret);
    let resp = verify_mfa(&app, &flow_token, "totp", &code).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");
}

/// Restricted MFA must use the transaction already holding the writer. A session-insert failure
/// must roll back recovery-code consumption and flow completion before any cookies are returned.
#[actix_web::test]
async fn restricted_mfa_session_issuance_shares_flow_transaction_and_rolls_back_on_failure() {
    use aster_drive::db::repository::user_repo;
    use aster_drive_model::entities::auth_session;
    use sea_orm::ConnectionTrait;

    for inject_failure in [false, true] {
        let state = common::setup().await;
        if inject_failure && state.writer_db().get_database_backend() != sea_orm::DbBackend::Sqlite
        {
            continue; // The rollback trigger is deliberately SQLite-specific.
        }
        let app = create_test_app!(state.clone());
        register_user(
            &app,
            "restrictedmfa",
            "restrictedmfa@example.com",
            "password123",
        )
        .await;
        let (access, _) = login_user!(app, "restrictedmfa", "password123");
        let (_, _, recovery_codes) = enable_totp(&app, &access).await;
        let user = user_repo::find_by_username(state.writer_db(), "restrictedmfa")
            .await
            .unwrap()
            .unwrap();
        let mut active = user.clone().into_active_model();
        active.must_change_password = Set(true);
        active.update(state.writer_db()).await.unwrap();
        let response = login_raw(&app, "restrictedmfa", "password123").await;
        let body: Value = test::read_body_json(response).await;
        assert_eq!(body["data"]["status"], "mfa_required");
        let flow = body["data"]["flow_token"].as_str().unwrap();
        let recovery = &recovery_codes[0];
        if inject_failure {
            let before = auth_session::Entity::find()
                .count(state.writer_db())
                .await
                .unwrap();
            state.writer_db().execute_unprepared(
                "CREATE TRIGGER fail_restricted_mfa_session BEFORE INSERT ON auth_sessions BEGIN SELECT RAISE(ABORT, 'injected session failure'); END;"
            ).await.unwrap();
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                verify_mfa(&app, flow, "recovery_code", recovery),
            )
            .await
            .expect("MFA issuance must not reacquire its own writer connection");
            assert_eq!(response.status(), 500);
            assert!(common::extract_cookie(&response, "aster_access").is_none());
            assert!(common::extract_cookie(&response, "aster_refresh").is_none());
            assert_eq!(
                auth_session::Entity::find()
                    .count(state.writer_db())
                    .await
                    .unwrap(),
                before
            );
            state
                .writer_db()
                .execute_unprepared("DROP TRIGGER fail_restricted_mfa_session")
                .await
                .unwrap();
        }
        // The same flow and recovery code must remain usable after a failed session write.
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            verify_mfa(&app, flow, "recovery_code", recovery),
        )
        .await
        .expect("restricted MFA issuance must finish inside its flow transaction");
        assert_eq!(response.status(), StatusCode::OK);
        let access = common::extract_cookie(&response, "aster_access").unwrap();
        let body: Value = test::read_body_json(response).await;
        assert_eq!(body["data"]["status"], "password_change_required");
        let (claims, _) =
            aster_drive::services::auth::local::authenticate_access_token(&state, &access)
                .await
                .unwrap();
        assert!(claims.password_change);
        assert!(
            aster_drive::db::repository::auth_session_repo::find_by_id_for_user(
                state.writer_db(),
                user.id,
                &claims.sid
            )
            .await
            .unwrap()
            .is_some()
        );
    }
}

#[tokio::test]
async fn password_first_factor_mfa_flow_rechecks_hot_updated_login_policy() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    register_user(&app, "mfapolicy", "mfapolicy@example.com", "password123").await;
    let (access, _) = login_user!(app, "mfapolicy", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "mfapolicy", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        "false",
    ));
    let resp = verify_mfa(&app, &flow_token, "totp", &totp_code(&secret)).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.password_login_disabled");

    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        "true",
    ));
    let resp = verify_mfa(&app, &flow_token, "totp", &totp_code(&secret)).await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "rejected MFA flow must remain unused"
    );
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
}

#[tokio::test]
async fn test_totp_user_email_code_fallback_requires_separate_policy() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "totpfallback",
        "totpfallback@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "totpfallback", "password123");
    let _ = enable_totp(&app, &access).await;

    apply_email_code_login_config(&state, false);
    let resp = login_raw(&app, "totpfallback", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    assert_eq!(
        body["data"]["methods"],
        serde_json::json!(["totp", "recovery_code"])
    );

    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
        "true",
    ));
    let resp = login_raw(&app, "totpfallback", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["methods"],
        serde_json::json!(["totp", "recovery_code", "email_code"])
    );
}

#[tokio::test]
async fn test_mfa_wrong_totp_attempts_eventually_consume_flow() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "attempts", "attempts@example.com", "password123").await;
    let (access, _) = login_user!(app, "attempts", "password123");
    let _ = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "attempts", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    for index in 0..5 {
        let resp = verify_mfa(&app, &flow_token, "totp", "000000").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body: Value = test::read_body_json(resp).await;
        if index < 4 {
            assert_eq!(body["code"], "auth.mfa_code_invalid");
        } else {
            assert_eq!(body["code"], "auth.mfa_attempts_exceeded");
        }
    }
}

#[tokio::test]
async fn test_expired_mfa_flow_cannot_login() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    register_user(&app, "expiredmfa", "expiredmfa@example.com", "password123").await;
    let (access, _) = login_user!(app, "expiredmfa", "password123");
    let _ = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "expiredmfa", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let flow_hash = aster_forge_crypto::sha256_hex(flow_token.as_bytes());
    let flow = aster_drive_model::entities::mfa_login_flow::Entity::find()
        .filter(aster_drive_model::entities::mfa_login_flow::Column::FlowTokenHash.eq(flow_hash))
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    let mut active = flow.into_active_model();
    active.expires_at = Set(SystemClock.now() - Duration::seconds(1));
    active.update(&db).await.unwrap();

    let resp = verify_mfa(&app, &flow_token, "totp", "123456").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.mfa_flow_expired");
}

#[tokio::test]
async fn test_recovery_code_can_be_used_once() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "recovery", "recovery@example.com", "password123").await;
    let (access, _) = login_user!(app, "recovery", "password123");
    let (_factor_id, _secret, recovery_codes) = enable_totp(&app, &access).await;
    let recovery_code = recovery_codes.first().unwrap().clone();

    let resp = login_raw(&app, "recovery", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = verify_mfa(&app, &flow_token, "recovery_code", &recovery_code).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = login_raw(&app, "recovery", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let second_flow = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = verify_mfa(&app, &second_flow, "recovery_code", &recovery_code).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_concurrent_recovery_code_verification_has_one_winner_across_flows() {
    let mut state = common::setup().await;
    common::configure_test_password_hash_runtime(&mut state, 8, 2).await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "recoveryrace",
        "recoveryrace@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "recoveryrace", "password123");
    let (_factor_id, _secret, recovery_codes) = enable_totp(&app, &access).await;
    let recovery_code = recovery_codes.first().unwrap().clone();

    let first_login = login_raw(&app, "recoveryrace", "password123").await;
    let first_body: Value = test::read_body_json(first_login).await;
    let first_flow = first_body["data"]["flow_token"]
        .as_str()
        .unwrap()
        .to_string();
    let second_login = login_raw(&app, "recoveryrace", "password123").await;
    let second_body: Value = test::read_body_json(second_login).await;
    let second_flow = second_body["data"]["flow_token"]
        .as_str()
        .unwrap()
        .to_string();

    let (first, second) = tokio::join!(
        verify_mfa(&app, &first_flow, "recovery_code", &recovery_code),
        verify_mfa(&app, &second_flow, "recovery_code", &recovery_code),
    );
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::UNAUTHORIZED)
            .count(),
        1
    );

    let used = aster_drive_model::entities::mfa_recovery_code::Entity::find()
        .filter(aster_drive_model::entities::mfa_recovery_code::Column::UsedAt.is_not_null())
        .count(&db)
        .await
        .unwrap();
    assert_eq!(used, 1);
}

#[tokio::test]
async fn test_recovery_code_consume_cas_checks_user_hash_and_unused_state() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    register_user(
        &app,
        "recoverycas",
        "recoverycas@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "recoverycas", "password123");
    let _ = enable_totp(&app, &access).await;

    let row = aster_drive_model::entities::mfa_recovery_code::Entity::find()
        .order_by_asc(aster_drive_model::entities::mfa_recovery_code::Column::Id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();

    assert!(
        !aster_drive::db::repository::mfa_recovery_code_repo::mark_used_if_current(
            &db,
            row.id,
            row.user_id.saturating_add(1),
            &row.code_hash,
            SystemClock.now(),
        )
        .await
        .unwrap()
    );
    assert!(
        !aster_drive::db::repository::mfa_recovery_code_repo::mark_used_if_current(
            &db,
            row.id,
            row.user_id,
            "stale-code-hash",
            SystemClock.now(),
        )
        .await
        .unwrap()
    );
    assert!(
        aster_drive::db::repository::mfa_recovery_code_repo::mark_used_if_current(
            &db,
            row.id,
            row.user_id,
            &row.code_hash,
            SystemClock.now(),
        )
        .await
        .unwrap()
    );
    assert!(
        !aster_drive::db::repository::mfa_recovery_code_repo::mark_used_if_current(
            &db,
            row.id,
            row.user_id,
            &row.code_hash,
            SystemClock.now(),
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn test_totp_method_with_recovery_code_returns_mfa_code_invalid() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(
        &app,
        "wrongmethod",
        "wrongmethod@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "wrongmethod", "password123");
    let (_factor_id, _secret, recovery_codes) = enable_totp(&app, &access).await;
    let recovery_code = recovery_codes.first().unwrap().clone();

    let resp = login_raw(&app, "wrongmethod", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = verify_mfa(&app, &flow_token, "totp", &recovery_code).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.mfa_code_invalid");
    assert_ne!(body["msg"], "TOTP code must be a 6 digit number");
}

#[tokio::test]
async fn test_regenerate_recovery_codes_accepts_recovery_code_without_password() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "regen", "regen@example.com", "password123").await;
    let (access, _) = login_user!(app, "regen", "password123");
    let (_factor_id, _secret, recovery_codes) = enable_totp(&app, &access).await;
    let recovery_code = recovery_codes.first().unwrap().clone();

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": recovery_code }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
    assert_eq!(body["data"].as_array().unwrap().len(), 10);
}

#[tokio::test]
async fn test_regenerate_recovery_codes_wrong_code_returns_mfa_error_code() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "regenbad", "regenbad@example.com", "password123").await;
    let (access, _) = login_user!(app, "regenbad", "password123");
    let _ = enable_totp(&app, &access).await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": "000000" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_code_invalid");
    assert_eq!(body["error"]["retryable"], false);
    assert!(body["error"].get("internal_code").is_none());
}

#[tokio::test]
async fn test_delete_mfa_factor_accepts_totp_without_password() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    register_user(&app, "disablemfa", "disablemfa@example.com", "password123").await;
    let (access, _) = login_user!(app, "disablemfa", "password123");
    let (factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/auth/mfa/factors/{factor_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": totp_code(&secret) }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");

    let factors = aster_drive_model::entities::mfa_factor::Entity::find()
        .filter(aster_drive_model::entities::mfa_factor::Column::Id.eq(factor_id))
        .all(&db)
        .await
        .unwrap();
    assert!(factors.is_empty());
}

#[tokio::test]
async fn test_old_mfa_flow_cannot_login_after_password_reset() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    let (admin_access, _) = register_and_login!(app);
    let stale_user_id = admin_create_user!(
        app,
        &admin_access,
        "stale2",
        "stale2@example.com",
        "password123"
    );
    let (access, _) = login_user!(app, "stale2", "password123");
    let (_factor_id, secret, _codes) = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "stale2", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let req = test::TestRequest::put()
        .uri(&format!("/api/v1/admin/users/{stale_user_id}/password"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "password": "newpassword123" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let code = totp_code(&secret);
    let resp = verify_mfa(&app, &flow_token, "totp", &code).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.mfa_flow_invalid");

    let active_sessions = aster_drive_model::entities::auth_session::Entity::find()
        .filter(aster_drive_model::entities::auth_session::Column::UserId.eq(stale_user_id))
        .all(&db)
        .await
        .unwrap();
    assert!(active_sessions.is_empty());
}

#[tokio::test]
async fn test_disabled_user_cannot_exchange_existing_mfa_flow() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (admin_access, _) = register_and_login!(app);
    let user_id = admin_create_user!(
        app,
        &admin_access,
        "disabledmfa",
        "disabledmfa@example.com",
        "password123"
    );
    let (access, _) = login_user!(app, "disabledmfa", "password123");
    let (_factor_id, secret, _codes) = enable_totp(&app, &access).await;

    let resp = login_raw(&app, "disabledmfa", "password123").await;
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"].as_str().unwrap().to_string();

    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{user_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "status": "disabled" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let code = totp_code(&secret);
    let resp = verify_mfa(&app, &flow_token, "totp", &code).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(common::extract_cookie(&resp, "aster_access").is_none());
    assert!(common::extract_cookie(&resp, "aster_refresh").is_none());
}

#[tokio::test]
async fn test_admin_reset_mfa_clears_factors_and_revokes_sessions() {
    let state = common::setup().await;
    let db = state.writer_db().clone();
    let app = create_test_app!(state);
    let (admin_access, _) = register_and_login!(app);
    let user_id = admin_create_user!(
        app,
        &admin_access,
        "resetmfa",
        "resetmfa@example.com",
        "password123"
    );
    let (access, _) = login_user!(app, "resetmfa", "password123");
    let _ = enable_totp(&app, &access).await;

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/users/{user_id}/mfa"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let factors = aster_drive_model::entities::mfa_factor::Entity::find()
        .filter(aster_drive_model::entities::mfa_factor::Column::UserId.eq(user_id))
        .all(&db)
        .await
        .unwrap();
    assert!(factors.is_empty());

    let resp = login_raw(&app, "resetmfa", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(common::extract_cookie(&resp, "aster_access").is_some());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "authenticated");
}

#[tokio::test]
async fn test_totp_sensitive_confirmation_rejects_code_replay() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "totpreplay", "totpreplay@example.com", "password123").await;
    let (access, _) = login_user!(app, "totpreplay", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;

    let code = totp_code(&secret);

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": code }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");

    // 同一个验证码在时间窗口内仍然能通过算法校验，但已被消费：
    // 第二次敏感确认必须按无效码拒绝。
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": code }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body:#?}");
    assert_eq!(body["code"], "auth.mfa_code_invalid");

    // 新窗口的码仍然可用（清理与记录不影响合法使用者）。
    let fresh = totp::code_for_time(
        &totp::decode_secret(&secret).unwrap(),
        SystemClock.now() + Duration::seconds(30),
    )
    .unwrap();
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({ "code": fresh }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{body:#?}");
}

#[tokio::test]
async fn test_totp_sensitive_confirmation_allows_only_one_concurrent_code_consumer() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(&app, "tsenscon", "tsenscon@example.com", "password123").await;
    let (access, _) = login_user!(app, "tsenscon", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;
    let code = totp_code(&secret);

    let make_request = || {
        test::TestRequest::post()
            .uri("/api/v1/auth/mfa/recovery-codes/regenerate")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(serde_json::json!({ "code": code }))
            .to_request()
    };
    let (first, second) = futures::join!(
        test::call_service(&app, make_request()),
        test::call_service(&app, make_request()),
    );
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1,
        "the unique (factor_id, time_step) insert must have one sensitive-action winner"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::UNAUTHORIZED)
            .count(),
        1,
        "the concurrent sensitive-action replay must be rejected"
    );
}

#[tokio::test]
async fn test_totp_login_challenge_rejects_cross_flow_code_replay() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(
        &app,
        "totpflowreplay",
        "totpflowreplay@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "totpflowreplay", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;

    let code = totp_code(&secret);

    // 第一个登录 flow 用当前码完成认证。
    let resp = login_raw(&app, "totpflowreplay", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    let first_flow = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = verify_mfa(&app, &first_flow, "totp", &code).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // 第二个并发 flow 重放同一码：算法校验通过但码已消费，必须失败。
    let resp = login_raw(&app, "totpflowreplay", "password123").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "mfa_required");
    let second_flow = body["data"]["flow_token"].as_str().unwrap().to_string();
    let resp = verify_mfa(&app, &second_flow, "totp", &code).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_totp_login_challenge_allows_only_one_concurrent_code_consumer() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    register_user(
        &app,
        "totpconcurrent",
        "totpconcurrent@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "totpconcurrent", "password123");
    let (_factor_id, secret, _recovery_codes) = enable_totp(&app, &access).await;
    let first = login_raw(&app, "totpconcurrent", "password123").await;
    let first_body: Value = test::read_body_json(first).await;
    let first_flow = first_body["data"]["flow_token"]
        .as_str()
        .unwrap()
        .to_string();
    let second = login_raw(&app, "totpconcurrent", "password123").await;
    let second_body: Value = test::read_body_json(second).await;
    let second_flow = second_body["data"]["flow_token"]
        .as_str()
        .unwrap()
        .to_string();
    let code = totp_code(&secret);

    let (first, second) = futures::join!(
        verify_mfa(&app, &first_flow, "totp", &code),
        verify_mfa(&app, &second_flow, "totp", &code),
    );
    let statuses = [first.status(), second.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1,
        "the unique (factor_id, time_step) insert must have one winner"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::UNAUTHORIZED)
            .count(),
        1,
        "the concurrent replay must be rejected"
    );
}

#[tokio::test]
async fn test_totp_used_steps_cascade_when_factor_is_deleted() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "totpcascade",
        "totpcascade@example.com",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "totpcascade", "password123");
    let (factor_id, _secret, _recovery_codes) = enable_totp(&app, &access).await;

    mfa_totp_used_step::Entity::insert(mfa_totp_used_step::ActiveModel {
        factor_id: Set(factor_id),
        time_step: Set(SystemClock.now().timestamp() / 30),
        used_at: Set(SystemClock.now()),
        ..Default::default()
    })
    .exec(state.writer_db())
    .await
    .expect("used step should be inserted for the factor");
    assert_eq!(
        mfa_totp_used_step::Entity::find()
            .filter(mfa_totp_used_step::Column::FactorId.eq(factor_id))
            .count(state.writer_db())
            .await
            .unwrap(),
        1
    );

    mfa_factor::Entity::delete_by_id(factor_id)
        .exec(state.writer_db())
        .await
        .expect("factor deletion should cascade to used steps");
    assert_eq!(
        mfa_totp_used_step::Entity::find()
            .filter(mfa_totp_used_step::Column::FactorId.eq(factor_id))
            .count(state.writer_db())
            .await
            .unwrap(),
        0
    );
}

/// A used step is recorded once. A unique violation on an index other than the
/// `(factor_id, time_step)` conflict target is still a replay, never a database error; an
/// unrelated failure (an unknown factor) is not mistaken for one.
#[tokio::test]
async fn test_totp_used_step_unique_conflicts_are_replays_and_other_errors_propagate() {
    use aster_drive::api::api_error_code::ApiErrorCode;
    use aster_drive::db::repository::mfa_totp_used_step_repo::record_used_step;
    use sea_orm::ConnectionTrait;

    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    register_user(&app, "totpreplay", "totpreplay@example.com", "password123").await;
    let (access, _) = login_user!(app, "totpreplay", "password123");
    let (factor_id, _secret, _recovery_codes) = enable_totp(&app, &access).await;
    let db = state.writer_db();
    let now = SystemClock.now();
    let step = now.timestamp() / 30;

    assert!(record_used_step(db, factor_id, step, now).await.unwrap());
    assert!(!record_used_step(db, factor_id, step, now).await.unwrap());

    // An index the insert's conflict target does not name: another step of the same factor
    // now collides there.
    db.execute_unprepared(
        "CREATE UNIQUE INDEX test_mfa_totp_used_steps_factor ON mfa_totp_used_steps (factor_id)",
    )
    .await
    .unwrap();
    assert!(
        !record_used_step(db, factor_id, step + 1, now)
            .await
            .unwrap()
    );

    let error = record_used_step(db, factor_id + 1_000, step, now)
        .await
        .expect_err("an unknown factor violates the foreign key");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
}

/// More concurrent requests than the budget must still commit exactly five failures. The valid
/// recovery factor remains unused when the exhausted flow is presented again.
#[tokio::test]
async fn test_mfa_concurrent_failures_cannot_overrun_budget_or_consume_valid_factor() {
    use aster_drive::{
        db::repository::mfa_login_flow_repo,
        services::{auth::mfa, ops::audit::AuditRequestInfo},
    };
    use aster_drive_model::types::MfaMethod;
    let state = common::setup_with_pool_size(12).await;
    let app = create_test_app!(state.clone());
    register_user(
        &app,
        "parallelmfa",
        "parallelmfa@example.test",
        "password123",
    )
    .await;
    let (access, _) = login_user!(app, "parallelmfa", "password123");
    let (_, _, recovery) = enable_totp(&app, &access).await;
    let response = login_raw(&app, "parallelmfa", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let token = body["data"]["flow_token"].as_str().unwrap();
    let hash = aster_forge_crypto::sha256_hex(token.as_bytes());
    let audit = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let gate = Arc::new(tokio::sync::Barrier::new(12));
    let results = futures::future::join_all((0..12).map(|_| {
        let gate = gate.clone();
        let state = &state;
        let audit = &audit;
        async move {
            gate.wait().await;
            // Invalid syntax gives a deterministic mismatch, independent of the clock's TOTP.
            mfa::verify_challenge(state, token, MfaMethod::Totp, "invalid", audit, None).await
        }
    }))
    .await;
    assert!(results.iter().all(Result::is_err));
    let flow = mfa_login_flow_repo::find_by_flow_token_hash(state.writer_db(), &hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(flow.attempt_count, 5);
    assert!(flow.consumed_at.is_some());
    assert!(
        mfa::verify_challenge(
            &state,
            token,
            MfaMethod::RecoveryCode,
            &recovery[0],
            &audit,
            None
        )
        .await
        .is_err()
    );
    // A fresh flow shares the account cooldown. After it expires the denied
    // verification's recovery code remains unconsumed and usable.
    let response = login_raw(&app, "parallelmfa", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let new_token = body["data"]["flow_token"].as_str().unwrap();
    assert!(
        mfa::verify_challenge(
            &state,
            new_token,
            MfaMethod::RecoveryCode,
            &recovery[0],
            &audit,
            None
        )
        .await
        .is_err()
    );
    let mut expired = account_budget(state.writer_db(), flow.user_id, "login")
        .await
        .into_active_model();
    expired.blocked_until = Set(Some(SystemClock.now() - Duration::seconds(1)));
    expired.update(state.writer_db()).await.unwrap();
    mfa::verify_challenge(
        &state,
        body["data"]["flow_token"].as_str().unwrap(),
        MfaMethod::RecoveryCode,
        &recovery[0],
        &audit,
        None,
    )
    .await
    .unwrap();
}

/// The final wrong guess and a matching factor may arrive together. Whichever holds the flow
/// guard first decides the outcome; a factor can never win after failure number five committed.
#[tokio::test]
async fn test_mfa_matching_factor_races_last_failure_without_bypassing_budget() {
    use aster_drive::{
        db::repository::mfa_login_flow_repo,
        services::{auth::mfa, ops::audit::AuditRequestInfo},
    };
    use aster_drive_model::types::MfaMethod;
    let state = common::setup_with_pool_size(4).await;
    let app = create_test_app!(state.clone());
    register_user(&app, "lastmfa", "lastmfa@example.test", "password123").await;
    let (access, _) = login_user!(app, "lastmfa", "password123");
    let (_, _, recovery) = enable_totp(&app, &access).await;
    let response = login_raw(&app, "lastmfa", "password123").await;
    let body: Value = test::read_body_json(response).await;
    let token = body["data"]["flow_token"].as_str().unwrap();
    let audit = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    for _ in 0..4 {
        assert!(
            mfa::verify_challenge(&state, token, MfaMethod::Totp, "invalid", &audit, None)
                .await
                .is_err()
        );
    }
    let (wrong, matching) = tokio::join!(
        mfa::verify_challenge(&state, token, MfaMethod::Totp, "invalid", &audit, None),
        mfa::verify_challenge(
            &state,
            token,
            MfaMethod::RecoveryCode,
            &recovery[0],
            &audit,
            None
        )
    );
    assert!(wrong.is_err());
    let flow = mfa_login_flow_repo::find_by_flow_token_hash(
        state.writer_db(),
        &aster_forge_crypto::sha256_hex(token.as_bytes()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(flow.consumed_at.is_some());
    match matching {
        Ok(_) => assert_eq!(flow.attempt_count, 4),
        Err(_) => assert_eq!(flow.attempt_count, 5),
    }
}
