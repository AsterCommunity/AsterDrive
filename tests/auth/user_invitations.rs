//! 集成测试：invitations on Forge's invitation flow.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;

use actix_web::test;
use aster_drive::config::{auth_runtime, local_email_policy, mail, site_url};
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::mail::template::MailTemplate;
use aster_drive_model::types::AuditAction;
use aster_forge_audit::{AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery};
use aster_forge_mail::{MailMessage, MailOutboxEntry, MailOutboxStatus};
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde_json::Value;

macro_rules! create_invitation {
    ($app:expr, $admin_token:expr, $email:expr) => {{
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/users/invitations")
            .insert_header(("Cookie", common::access_cookie_header(&$admin_token)))
            .insert_header(common::csrf_header_for(&$admin_token))
            .set_json(serde_json::json!({ "email": $email }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 201, "create invitation should return 201");
        let body: Value = test::read_body_json(resp).await;
        body["data"].clone()
    }};
}

macro_rules! create_invitation_with_status {
    ($app:expr, $admin_token:expr, $email:expr) => {{
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/users/invitations")
            .insert_header(("Cookie", common::access_cookie_header(&$admin_token)))
            .insert_header(common::csrf_header_for(&$admin_token))
            .set_json(serde_json::json!({ "email": $email }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        (status, body)
    }};
}

macro_rules! accept_invitation_with_status {
    ($app:expr, $token:expr, $username:expr, $password:expr) => {{
        let req = test::TestRequest::post()
            .uri(&format!(
                "/api/v1/auth/invitations/{}/accept",
                urlencoding::encode($token)
            ))
            .set_json(serde_json::json!({
                "username": $username,
                "password": $password
            }))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        (status, body)
    }};
}

macro_rules! verify_invitation_with_status {
    ($app:expr, $token:expr) => {{
        let req = test::TestRequest::get()
            .uri(&format!(
                "/api/v1/auth/invitations/{}",
                urlencoding::encode($token)
            ))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        (status, body)
    }};
}

macro_rules! list_invitations {
    ($app:expr, $admin_token:expr) => {{
        let req = test::TestRequest::get()
            .uri("/api/v1/admin/users/invitations?limit=20")
            .insert_header(("Cookie", common::access_cookie_header(&$admin_token)))
            .insert_header(common::csrf_header_for(&$admin_token))
            .to_request();
        let resp = test::call_service(&$app, req).await;
        assert_eq!(resp.status(), 200, "list invitations should return 200");
        let body: Value = test::read_body_json(resp).await;
        body["data"].clone()
    }};
}

/// Builds the app with the auth HTTP rate tier off so each focused scenario is not refused by
/// the burst limit; the invitation allowance itself is Forge's flow store and stays enabled.
fn without_auth_rate_limit(state: &PrimaryAppState) -> PrimaryAppState {
    let mut config = (*state.config).clone();
    config.rate_limit.auth.enabled = false;
    PrimaryAppState {
        config: std::sync::Arc::new(config),
        ..state.clone()
    }
}

fn configure_invitations(state: &PrimaryAppState) {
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

fn token_from_url(url: &str) -> String {
    let (_, rest) = url
        .split_once("#token=")
        .expect("invitation link should carry the token in the fragment");
    rest.split('&').next().unwrap_or(rest).to_string()
}

fn invitation_token_from_message(message: &MailMessage) -> String {
    let marker = "/invite#token=";
    let (_, rest) = message
        .text_body
        .split_once(marker)
        .expect("invitation mail should carry the fragment link");
    let token: String = rest
        .chars()
        .take_while(|ch| !matches!(ch, '"' | '\'' | '<' | '>' | '&' | ' ' | '\r' | '\n'))
        .collect();
    assert!(!token.is_empty(), "invitation link should carry a token");
    token
}

async fn token_for_email(
    state: &PrimaryAppState,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
    email: &str,
) -> String {
    let db = state.writer_db().clone();
    let runtime_config = state.runtime_config.clone();
    let mail_sender = state.mail_sender.clone();
    common::flush_mail_outbox_with(&db, &runtime_config, &mail_sender).await;
    let message = mailbox
        .messages()
        .into_iter()
        .rev()
        .find(|message| message.to.address == email)
        .expect("invitation mail should be sent");
    invitation_token_from_message(&message)
}

async fn latest_invitation_outbox(state: &PrimaryAppState) -> MailOutboxEntry {
    state
        .mail_outbox_store()
        .find_latest(&[MailTemplate::UserInvitation.code()])
        .await
        .expect("mail outbox lookup should succeed")
        .expect("user invitation outbox row should exist")
}

async fn audit_entries_for(state: &PrimaryAppState, actions: &[AuditAction]) -> Vec<AuditLogEntry> {
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
        let page = state
            .audit_store()
            .find_with_filters_cursor(AuditLogQuery {
                filter: AuditLogFilter::default(),
                order: AuditLogOrder {
                    key: aster_forge_audit::AuditLogSortKey::Id,
                    direction: aster_forge_api::SortOrder::Asc,
                },
                limit: aster_forge_api::PageLimit::new(500, 500),
                cursor: cursor.as_ref(),
            })
            .await
            .expect("audit query should succeed");
        entries.extend(
            page.items
                .into_iter()
                .filter(|entry| actions.iter().any(|action| action.as_str() == entry.action)),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    entries
}

/// Clears Forge's invitation allowance slots to model enough time passing for another mail.
async fn clear_invitation_allowances(db: &DatabaseConnection) {
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        "DELETE FROM aster_forge_auth_verification_cooldowns",
    ))
    .await
    .expect("invitation allowance slots should clear");
}

/// Makes the Forge invitation row already expired without depending on its timestamp encoding.
async fn expire_invitation(db: &DatabaseConnection, id: i64) {
    db.execute_raw(Statement::from_string(
        db.get_database_backend(),
        format!("UPDATE aster_forge_auth_invitations SET expires_at = issued_at WHERE id = {id}"),
    ))
    .await
    .expect("invitation expiry update should succeed");
}

fn listed_item(list: &Value, invitation_id: i64) -> Value {
    list["items"]
        .as_array()
        .expect("invitation list should be an array")
        .iter()
        .find(|item| item["id"].as_i64() == Some(invitation_id))
        .cloned()
        .expect("invitation should be listed")
}

#[actix_web::test]
async fn test_invitation_lifecycle_accepts_and_marks_user_email_verified() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let invitation = create_invitation!(app, admin_token, " Invited@Example.COM ");
    assert_eq!(invitation["email"], "invited@example.com");
    assert_eq!(invitation["status"], "pending");
    assert_eq!(invitation["mail_queued"], true);
    assert!(invitation.get("invitation_url").is_none());

    let list = list_invitations!(app, admin_token);
    let listed = listed_item(&list, invitation["id"].as_i64().unwrap());
    assert!(listed.get("invitation_url").is_none());
    assert_eq!(listed["email"], "invited@example.com");

    let outbox = latest_invitation_outbox(&state).await;
    assert_eq!(outbox.to_address, "invited@example.com");
    assert_eq!(outbox.template_code, MailTemplate::UserInvitation.code());
    assert_eq!(outbox.status, MailOutboxStatus::Pending);
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    let invitation_url = payload["invitation_url"]
        .as_str()
        .expect("invitation payload should carry the mailed link");
    assert!(invitation_url.starts_with("https://drive.example.test/invite#token="));
    let token = token_for_email(&state, &mailbox, "invited@example.com").await;
    assert_eq!(
        token_from_url(invitation_url),
        token,
        "the mailed link is the same token the outbox stored"
    );
    let message = mailbox.last_message().unwrap();
    assert_eq!(message.to.address, "invited@example.com");
    assert!(
        message
            .text_body
            .contains("https://drive.example.test/invite#token=")
    );

    let (status, body) = verify_invitation_with_status!(app, &token);
    assert_eq!(status, 200);
    assert_eq!(body["data"]["email"], "invited@example.com");

    let (status, body) = accept_invitation_with_status!(app, &token, "invited_user", "password123");
    assert_eq!(status, 201);
    assert_eq!(body["data"]["username"], "invited_user");
    assert_eq!(body["data"]["email"], "invited@example.com");
    assert_eq!(body["data"]["email_verified"], true);

    let list = list_invitations!(app, admin_token);
    let accepted = listed_item(&list, invitation["id"].as_i64().unwrap());
    assert_eq!(accepted["status"], "accepted");
    assert!(accepted["email"].is_null());
    assert_eq!(accepted["accepted_user_id"], body["data"]["id"]);
    assert!(accepted["accepted_at"].is_string());
    assert!(accepted.get("invitation_url").is_none());

    let (status, body) =
        accept_invitation_with_status!(app, &token, "invited_user_2", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");
    let (status, body) = verify_invitation_with_status!(app, &token);
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    aster_drive::services::ops::audit::flush(&state)
        .await
        .unwrap();
    let entries = audit_entries_for(&state, &[AuditAction::UserRegister]).await;
    assert!(
        entries
            .iter()
            .any(|entry| entry.entity_name.as_deref() == Some("invited_user")),
        "acceptance should be audited through Forge's flow audit"
    );
}

#[actix_web::test]
async fn test_invitation_uses_configured_ttl_for_expiry_and_mail_text() {
    let state = common::setup().await;
    configure_invitations(&state);
    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_USER_INVITATION_TTL_SECS_KEY,
        "3600",
    ));
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let invitation = create_invitation!(app, admin_token, "ttl@example.com");
    let created_at = DateTime::parse_from_rfc3339(invitation["created_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let expires_at = DateTime::parse_from_rfc3339(invitation["expires_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(expires_at - created_at, Duration::seconds(3600));

    let outbox = latest_invitation_outbox(&state).await;
    let payload: Value =
        serde_json::from_str(outbox.payload_json.as_ref()).expect("payload should be JSON");
    assert_eq!(payload["expires_in"], "1 hour");
}

#[actix_web::test]
async fn test_duplicate_invitation_supersedes_previous_pending_and_only_new_token_works() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let first = create_invitation!(app, admin_token, "Duplicate@Example.COM");
    let first_id = first["id"].as_i64().unwrap();
    let first_outbox = latest_invitation_outbox(&state).await;
    let first_payload: Value =
        serde_json::from_str(first_outbox.payload_json.as_ref()).expect("payload should be JSON");
    let first_token = token_from_url(first_payload["invitation_url"].as_str().unwrap());

    let (status, body) = create_invitation_with_status!(app, admin_token, "duplicate@example.com");
    assert_eq!(status, 429);
    assert_eq!(body["code"], "rate_limited");

    clear_invitation_allowances(&db).await;
    let second = create_invitation!(app, admin_token, "duplicate@example.com");
    let second_id = second["id"].as_i64().unwrap();
    let second_token = token_for_email(&state, &mailbox, "duplicate@example.com").await;
    assert_ne!(first_id, second_id);
    assert_ne!(first_token, second_token);
    assert_eq!(first["email"], "duplicate@example.com");
    assert_eq!(second["email"], "duplicate@example.com");

    let (status, body) = verify_invitation_with_status!(app, &first_token);
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    let list = list_invitations!(app, admin_token);
    assert_eq!(listed_item(&list, first_id)["status"], "revoked");
    assert_eq!(listed_item(&list, second_id)["status"], "pending");

    let (status, body) =
        accept_invitation_with_status!(app, &second_token, "duplicate_user", "password123");
    assert_eq!(status, 201);
    assert_eq!(body["data"]["email"], "duplicate@example.com");
}

#[actix_web::test]
async fn test_invitation_revoke_blocks_accept_and_rejects_non_pending_revoke() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let invitation = create_invitation!(app, admin_token, "revoked@example.com");
    let invitation_id = invitation["id"].as_i64().unwrap();
    let token = token_for_email(&state, &mailbox, "revoked@example.com").await;

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/users/invitations/{invitation_id}/revoke"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "revoked");
    assert!(body["data"]["revoked_at"].is_string());
    assert!(body["data"].get("invitation_url").is_none());

    let (status, body) = accept_invitation_with_status!(app, &token, "revoked_user", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");
    let (status, body) = verify_invitation_with_status!(app, &token);
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/users/invitations/{invitation_id}/revoke"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.invitation_revoked");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/users/invitations/9999/revoke")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 404);
}

#[actix_web::test]
async fn test_invitation_create_and_revoke_audit_invitation_entity() {
    let state = common::setup().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let invitation = create_invitation!(app, admin_token, "audit-invite@example.com");
    let invitation_id = invitation["id"].as_i64().unwrap();

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/users/invitations/{invitation_id}/revoke"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    aster_drive::services::ops::audit::flush(&state)
        .await
        .unwrap();
    let entries = audit_entries_for(
        &state,
        &[
            AuditAction::AdminCreateInvitation,
            AuditAction::AdminRevokeInvitation,
        ],
    )
    .await;

    let create = entries
        .iter()
        .find(|entry| entry.action == AuditAction::AdminCreateInvitation.as_str())
        .expect("create invitation audit should be recorded");
    assert_eq!(create.entity_type, "invitation");
    assert_eq!(create.entity_id, Some(invitation_id));
    assert_eq!(
        create.entity_name.as_deref(),
        Some("audit-invite@example.com")
    );

    let revoke = entries
        .iter()
        .find(|entry| entry.action == AuditAction::AdminRevokeInvitation.as_str())
        .expect("revoke invitation audit should be recorded");
    assert_eq!(revoke.entity_type, "invitation");
    assert_eq!(revoke.entity_id, Some(invitation_id));
    assert_eq!(
        revoke.entity_name.as_deref(),
        Some("audit-invite@example.com")
    );
}

#[actix_web::test]
async fn test_invitation_expiry_is_judged_by_list_verify_and_accept() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let db = state.writer_db().clone();
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let invitation = create_invitation!(app, admin_token, "expired@example.com");
    let invitation_id = invitation["id"].as_i64().unwrap();
    let token = token_for_email(&state, &mailbox, "expired@example.com").await;
    expire_invitation(&db, invitation_id).await;

    let list = list_invitations!(app, admin_token);
    let item = listed_item(&list, invitation_id);
    assert_eq!(item["status"], "expired");
    assert!(item.get("invitation_url").is_none());

    let (status, body) = verify_invitation_with_status!(app, &token);
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    let (status, body) = accept_invitation_with_status!(app, &token, "expired_user", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/users/invitations/{invitation_id}/revoke"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.invitation_expired");
}

#[actix_web::test]
async fn test_invitation_accept_rejects_conflicts_invalid_token_and_bad_credentials() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);
    admin_create_user!(
        app,
        admin_token,
        "existinguser",
        "existing@example.com",
        "password123"
    );

    let (status, body) = create_invitation_with_status!(app, admin_token, "existing@example.com");
    assert_eq!(status, 400);
    // Responses never say which identity field collided.
    assert_eq!(body["code"], "auth.identifier_exists");

    let invitation = create_invitation!(app, admin_token, "conflict@example.com");
    let token = token_for_email(&state, &mailbox, "conflict@example.com").await;
    assert_eq!(invitation["status"], "pending");

    let (status, body) = accept_invitation_with_status!(app, &token, "existinguser", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.identifier_exists");

    let (status, body) = accept_invitation_with_status!(app, &token, "ab", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "bad_request");

    let (status, body) = accept_invitation_with_status!(app, &token, "valid_new_user", "short");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "bad_request");

    let (status, body) =
        accept_invitation_with_status!(app, "not-a-real-token", "valid_new_user", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.invitation_invalid");

    let (status, body) =
        accept_invitation_with_status!(app, &token, "valid_new_user", "password123");
    assert_eq!(
        status, 201,
        "a refused attempt should leave the invitation usable"
    );
    assert_eq!(body["data"]["email"], "conflict@example.com");
}

#[actix_web::test]
async fn test_invitations_require_admin_but_accept_when_public_registration_disabled() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);
    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_ALLOW_USER_REGISTRATION_KEY,
        "false",
    ));
    admin_create_user!(
        app,
        admin_token,
        "plainuser",
        "plain@example.com",
        "password123"
    );
    let (plain_token, _) = login_user!(app, "plainuser", "password123");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/users/invitations")
        .insert_header(("Cookie", common::access_cookie_header(&plain_token)))
        .insert_header(common::csrf_header_for(&plain_token))
        .set_json(serde_json::json!({ "email": "blocked-admin@example.com" }))
        .to_request();
    let err = test::try_call_service(&app, req).await.unwrap_err();
    assert_eq!(err.error_response().status(), 403);

    let _ = create_invitation!(app, admin_token, "closed-registration@example.com");
    let token = token_for_email(&state, &mailbox, "closed-registration@example.com").await;

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .set_json(serde_json::json!({
            "username": "public_closed",
            "email": "public-closed@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.registration_disabled");

    let (status, body) =
        accept_invitation_with_status!(app, &token, "closedreguser", "password123");
    assert_eq!(status, 201);
    assert_eq!(body["data"]["email"], "closed-registration@example.com");
}

#[actix_web::test]
async fn invitation_acceptance_is_blocked_when_password_login_is_disabled() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);
    let _ = create_invitation!(app, admin_token, "password-disabled-invite@example.com");
    let invitation_token =
        token_for_email(&state, &mailbox, "password-disabled-invite@example.com").await;

    state.runtime_config.apply(common::system_config_model(
        auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        "false",
    ));

    let (status, body) =
        accept_invitation_with_status!(app, &invitation_token, "blocked_by_policy", "password123");
    assert_eq!(status, 403);
    assert_eq!(body["code"], "auth.password_login_disabled");

    let (status, body) =
        create_invitation_with_status!(app, admin_token, "also-disabled@example.com");
    assert_eq!(status, 403);
    assert_eq!(body["code"], "auth.password_login_disabled");

    let list = list_invitations!(app, admin_token);
    let pending = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["email"] == "password-disabled-invite@example.com")
        .expect("invitation should remain listed");
    assert_eq!(pending["status"], "pending");
    assert!(pending["accepted_user_id"].is_null());
}

#[actix_web::test]
async fn test_invitation_respects_local_email_policy_on_create_and_accept() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_invitations(&state);
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    state.runtime_config.apply(common::system_config_model(
        local_email_policy::AUTH_LOCAL_EMAIL_ALLOWLIST_KEY,
        r#"["allowed.test"]"#,
    ));

    let (status, body) = create_invitation_with_status!(app, admin_token, "blocked@example.com");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.email_not_allowlisted");

    let _ = create_invitation!(app, admin_token, "policy@allowed.test");
    let token = token_for_email(&state, &mailbox, "policy@allowed.test").await;

    state.runtime_config.apply(common::system_config_model(
        local_email_policy::AUTH_LOCAL_EMAIL_BLOCKLIST_KEY,
        r#"["policy@allowed.test"]"#,
    ));

    let (status, body) = verify_invitation_with_status!(app, &token);
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.email_blocked");

    let (status, body) = accept_invitation_with_status!(app, &token, "policy_user", "password123");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "auth.email_blocked");

    let list = list_invitations!(app, admin_token);
    let pending = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["email"] == "policy@allowed.test")
        .expect("invitation should remain listed");
    assert_eq!(pending["status"], "pending");
    assert!(pending["accepted_user_id"].is_null());
}

#[actix_web::test]
async fn inviting_needs_mail_delivery_and_public_site_url() {
    let state = common::setup().await;
    let app = create_test_app!(without_auth_rate_limit(&state));
    let (admin_token, _) = register_and_login!(app);

    let (status, body) = create_invitation_with_status!(app, admin_token, "no-mail@example.com");
    assert_eq!(status, 503);
    assert_eq!(body["code"], "mail.not_configured");

    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_SMTP_HOST_KEY,
        "smtp.example.test",
    ));
    state.runtime_config.apply(common::system_config_model(
        mail::MAIL_FROM_ADDRESS_KEY,
        "noreply@example.test",
    ));
    state.runtime_config.apply(common::system_config_model(
        site_url::PUBLIC_SITE_URL_KEY,
        "[]",
    ));
    let (status, body) = create_invitation_with_status!(app, admin_token, "nowhere@example.com");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "config.public_site_url_required");

    let list = list_invitations!(app, admin_token);
    assert_eq!(list["total"], 0, "a refused invitation keeps no row");

    configure_invitations(&state);
    let _ = create_invitation!(app, admin_token, "sent@example.com");
}
