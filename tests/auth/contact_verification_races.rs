//! Integration tests: races and cross-flow boundaries of the account flows on Forge's kernel.
//!
//! Forge owns the verification-token and allowance stores; these tests cover the product
//! boundaries Drive keeps: request paths that mail links do no database work, mailed links are
//! single-use, they are bound to the account and address they were issued for, and a changed or
//! disabled account stops them.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::time::Duration;

use crate::common;

use actix_web::test;
use aster_drive::runtime::{PrimaryAppState, SharedRuntimeState};
use aster_drive::services::auth::local;
use aster_drive::services::ops::audit::AuditRequestInfo;
use aster_drive::services::user::account::{UpdateUserInput, update as update_user};
use aster_drive_model::types::UserStatus;
use aster_forge_auth::accounts::lifecycle::AdminChange;
use aster_forge_auth::flows::AdminOutcome;
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_db::transaction::{begin_write, commit, with_transaction_effects};
use aster_forge_mail::MailOutboxWake;
use aster_forge_validation::email::NormalizedEmail;
use serde_json::{Value, json};

async fn fixture() -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender) {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    local::create_user_by_admin(&state, "alice", "alice@example.com", "password123", false)
        .await
        .unwrap();
    (state, mailbox)
}

async fn alice_id(state: &PrimaryAppState) -> i64 {
    aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "alice",
    )
    .await
    .unwrap()
    .expect("alice should exist")
    .id
}

async fn flush_flow_mail_until(
    state: &PrimaryAppState,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
    expected: usize,
) {
    let db = state.writer_db().clone();
    let runtime_config = state.runtime_config.clone();
    let mail_sender = state.mail_sender.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        common::flush_mail_outbox_with(&db, &runtime_config, &mail_sender).await;
        if mailbox.messages().len() >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {expected} mailed messages, got {}",
            mailbox.messages().len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn token_from_message(message: &aster_forge_mail::MailMessage, marker: &str) -> String {
    common::extract_token_from_mail_message(message, marker)
        .unwrap_or_else(|| panic!("{marker} missing from mail body"))
}

/// Moves an account's address through Forge's administration flow, as the admin surface does:
/// the address becomes proven and any pending email change is dropped.
async fn move_account_email(state: &PrimaryAppState, user_id: i64, email: &str) {
    let email = NormalizedEmail::parse(email).expect("valid email");
    let kernel = state.account_kernel();
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let wake = MailOutboxWake::new(
        state
            .mail_wakeup()
            .expect("primary state hosts the mail outbox")
            .clone(),
    );
    with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        wake,
        async |auth, wake| -> aster_drive::errors::Result<()> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(user_id), Recency::Any)
                .await
                .map_err(aster_drive::errors::AsterError::from)?
            else {
                return Err(aster_drive::errors::AsterError::record_not_found(format!(
                    "user #{user_id}"
                )));
            };
            let administered = kernel
                .flows()
                .administer_in(held, &[AdminChange::Email(&email)], &info, wake)
                .await
                .map_err(aster_drive::services::auth::kernel::map_flow_error)?;
            assert!(matches!(
                administered.outcome(),
                AdminOutcome::Done | AdminOutcome::NothingToDo
            ));
            Ok(())
        },
    )
    .await
    .unwrap();
}

#[actix_web::test]
async fn password_reset_request_path_does_no_database_work() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    // The one writer connection is held: a request path that touches the database waits here.
    let blocker = begin_write(state.writer_db()).await.unwrap();
    let request = |email: &'static str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": email }))
            .to_request()
    };
    let known = tokio::time::timeout(
        Duration::from_secs(2),
        test::call_service(&app, request("alice@example.com")),
    )
    .await
    .expect("known-address reset request must not wait on the writer");
    assert_eq!(known.status(), 200);
    let known_body: Value = test::read_body_json(known).await;
    let unknown = tokio::time::timeout(
        Duration::from_secs(2),
        test::call_service(&app, request("missing@example.com")),
    )
    .await
    .expect("unknown-address reset request must not wait on the writer");
    assert_eq!(unknown.status(), 200);
    let unknown_body: Value = test::read_body_json(unknown).await;
    assert_eq!(known_body, unknown_body);
    assert!(
        mailbox.messages().is_empty(),
        "worker is still blocked on the writer"
    );

    commit(blocker).await.unwrap();
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let messages = mailbox.messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].to.address, "alice@example.com");
    assert!(
        common::extract_token_from_mail_message(&messages[0], "/reset-password#token=").is_some(),
        "the reset link carries its secret in the fragment"
    );
}

#[actix_web::test]
async fn password_reset_duplicate_requests_mail_once_within_cooldown() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let request = || {
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "alice@example.com" }))
            .to_request()
    };
    for _ in 0..2 {
        let resp = test::call_service(&app, request()).await;
        assert_eq!(resp.status(), 200);
    }
    flush_flow_mail_until(&state, &mailbox, 1).await;
    tokio::task::yield_now().await;
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert_eq!(mailbox.messages().len(), 1);
}

#[actix_web::test]
async fn concurrent_password_reset_confirms_keep_one_password() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "alice@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("reset mail"),
        "/reset-password#token=",
    );

    let confirm = |password: &'static str, token: &str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/confirm")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "token": token, "new_password": password }))
            .to_request()
    };
    let (first, second) = tokio::join!(
        test::call_service(&app, confirm("first-new-password-123", &token)),
        test::call_service(&app, confirm("second-new-password-123", &token)),
    );
    let first_ok = first.status().is_success();
    let second_ok = second.status().is_success();
    assert_ne!(
        first_ok, second_ok,
        "one confirmation must consume the link"
    );
    let loser = if first_ok { second } else { first };
    assert_eq!(loser.status(), 400);
    let loser_body: Value = test::read_body_json(loser).await;
    assert_eq!(loser_body["code"], "auth.contact_verification_invalid");
    let winner_password = if first_ok {
        "first-new-password-123"
    } else {
        "second-new-password-123"
    };
    let loser_password = if first_ok {
        "second-new-password-123"
    } else {
        "first-new-password-123"
    };

    // The review the reset opened refuses an ordinary sign-in; a correct new password answers
    // that, the losing password is an ordinary 401.
    let login = |password: &str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "identifier": "alice", "password": password }))
            .to_request()
    };
    let resp = test::call_service(&app, login(winner_password)).await;
    assert_eq!(resp.status(), 403);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.access_review_pending");
    let resp = test::call_service(&app, login(loser_password)).await;
    assert_eq!(resp.status(), 401);
    let resp = test::call_service(&app, login("password123")).await;
    assert_eq!(resp.status(), 401);
}

#[actix_web::test]
async fn password_reset_link_is_invalid_after_the_account_email_moves() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let alice = alice_id(&state).await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "alice@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("reset mail"),
        "/reset-password#token=",
    );

    move_account_email(&state, alice, "alice-moved@example.com").await;
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/confirm")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "token": token, "new_password": "new-password-123" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.contact_verification_invalid");

    // The address the link was issued for is no longer the account's; the old password stays.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "identifier": "alice-moved@example.com", "password": "password123" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(
                json!({ "identifier": "alice-moved@example.com", "password": "new-password-123" }),
            )
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401);
}

#[actix_web::test]
async fn password_reset_link_is_invalid_after_the_account_is_disabled() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let alice = alice_id(&state).await;

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "alice@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("reset mail"),
        "/reset-password#token=",
    );

    update_user(
        &state,
        UpdateUserInput {
            id: alice,
            email_verified: None,
            role: None,
            status: Some(UserStatus::Disabled),
            must_change_password: None,
            storage_quota: None,
            policy_group_id: None,
        },
    )
    .await
    .unwrap();
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/confirm")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "token": token, "new_password": "new-password-123" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.contact_verification_invalid");
}

#[actix_web::test]
async fn email_change_link_is_invalid_after_the_account_email_moves() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let alice = alice_id(&state).await;
    let (access, _refresh) = login_user!(app, "alice", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(json!({ "new_email": "alice-next@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("email change mail"),
        "/login#token=",
    );

    move_account_email(&state, alice, "alice-moved@example.com").await;
    // The administrator's move sends its own notice to the former address; drain it first.
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    let messages_before_resend = mailbox.messages().len();
    let (access, _refresh) = login_user!(app, "alice-moved@example.com", "password123");
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/confirm")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .set_json(json!({ "token": token }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.contact_verification_invalid");

    // The moved address dropped the pending change; resending mails nothing again.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/resend")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .insert_header(common::csrf_header_for(&access))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert_eq!(mailbox.messages().len(), messages_before_resend);
    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email"], "alice-moved@example.com");
}

#[actix_web::test]
async fn email_change_confirmation_requires_the_same_account_session() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    local::create_user_by_admin(&state, "bobby", "bobby@example.com", "password123", false)
        .await
        .unwrap();
    let (alice_access, _) = login_user!(app, "alice", "password123");
    let (bob_access, _) = login_user!(app, "bobby", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .insert_header(common::csrf_header_for(&alice_access))
            .set_json(json!({ "new_email": "alice-next@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("email change mail"),
        "/login#token=",
    );

    let confirm = |access: &str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/confirm")
            .insert_header(("Cookie", common::access_cookie_header(access)))
            .insert_header(common::csrf_header_for(access))
            .set_json(json!({ "token": token }))
            .to_request()
    };
    let resp = test::call_service(&app, confirm(&bob_access)).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.contact_verification_invalid");

    let resp = test::call_service(&app, confirm(&alice_access)).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"], "changed");
}

#[actix_web::test]
async fn concurrent_activations_consume_the_link_once() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/register")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({
                "username": "pendinguser",
                "email": "pending@example.com",
                "password": "password123"
            }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 201);
    flush_flow_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(
        &mailbox.last_message().expect("activation mail"),
        "/login#token=",
    );

    let activate = || {
        test::TestRequest::post()
            .uri("/api/v1/auth/register/activate")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "token": token, "password": "password123" }))
            .to_request()
    };
    let (first, second) = tokio::join!(
        test::call_service(&app, activate()),
        test::call_service(&app, activate()),
    );
    let first_ok = first.status().is_success();
    let second_ok = second.status().is_success();
    assert_ne!(first_ok, second_ok, "one activation must consume the link");
    let (winner, loser) = if first_ok {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(loser.status(), 400);
    let loser_body: Value = test::read_body_json(loser).await;
    assert_eq!(loser_body["code"], "auth.contact_verification_invalid");
    let body: Value = test::read_body_json(winner).await;
    assert_eq!(body["data"]["status"], "authenticated");
}
