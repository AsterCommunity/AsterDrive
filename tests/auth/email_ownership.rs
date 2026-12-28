//! Confirmed-address-only email ownership on Forge's account kernel: pending email changes do
//! not reserve addresses, the confirmed unique index decides races, and normalization variants
//! collide.

#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use std::time::Duration;

use crate::common;

use actix_web::test;
use aster_drive::config::auth_runtime::AUTH_REGISTER_ACTIVATION_ENABLED_KEY;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use aster_forge_auth::AccountId;
use sea_orm::{ConnectionTrait, Statement};
use serde_json::{Value, json};

async fn fixture() -> (PrimaryAppState, aster_forge_mail::testing::MemoryMailSender) {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    state.runtime_config.apply(common::system_config_model(
        AUTH_REGISTER_ACTIVATION_ENABLED_KEY,
        "false",
    ));
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    local::create_user_by_admin(&state, "alice", "alice@example.com", "password123", false)
        .await
        .unwrap();
    (state, mailbox)
}

async fn flush_mail_until(
    state: &PrimaryAppState,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
    expected: usize,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        common::flush_mail_outbox_with(
            state.writer_db(),
            &state.runtime_config,
            &state.mail_sender,
        )
        .await;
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

fn token_from_message(message: &aster_forge_mail::MailMessage) -> String {
    common::extract_token_from_mail_message(message, "/login#token=")
        .unwrap_or_else(|| panic!("email change link missing from mail"))
}

async fn clear_flow_allowances(state: &PrimaryAppState) {
    state
        .writer_db()
        .execute_raw(Statement::from_string(
            state.writer_db().get_database_backend(),
            "DELETE FROM aster_forge_auth_verification_cooldowns",
        ))
        .await
        .expect("flow allowances should clear");
}

fn register_request(username: &str, email: &str, password: &str) -> actix_http::Request {
    test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(json!({
            "username": username,
            "email": email,
            "password": password
        }))
        .to_request()
}

#[actix_web::test]
async fn pending_email_change_does_not_reserve_the_address_for_a_later_registration() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let (alice_access, _) = login_user!(app, "alice", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .insert_header(common::csrf_header_for(&alice_access))
            .set_json(json!({ "new_email": "  Claimed@Example.COM " }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "success");
    assert_eq!(body["data"]["email"], "alice@example.com");
    flush_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(&mailbox.last_message().expect("email change mail"));

    // A pending change reserves nothing: B registers the same normalized address.
    let resp = test::call_service(
        &app,
        register_request("bobby", "claimed@example.com", "password123"),
    )
    .await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email"], "claimed@example.com");
    let _ = login_user!(app, "claimed@example.com", "password123");

    // A's confirmation now finds the address taken and changes nothing.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/confirm")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .insert_header(common::csrf_header_for(&alice_access))
            .set_json(json!({ "token": token }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"], "choose_another");

    let resp = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/me")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .to_request(),
    )
    .await;
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email"], "alice@example.com");

    let alice = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "alice",
    )
    .await
    .unwrap()
    .expect("alice should exist");
    let account = state
        .account_store()
        .find_in(state.writer_db(), AccountId::new(alice.id))
        .await
        .unwrap()
        .expect("alice account should exist");
    assert!(
        !account.has_pending_email(),
        "a losing confirmation clears the pending change"
    );
    let owner = aster_drive::db::repository::user_repo::find_by_email(
        state.writer_db(),
        state.account_store(),
        "claimed@example.com",
    )
    .await
    .unwrap()
    .expect("B should own the confirmed address");
    assert_eq!(owner.username, "bobby");
}

#[actix_web::test]
async fn pending_email_change_never_blocks_registration_or_resolves_login_and_reset() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    let (alice_access, _) = login_user!(app, "alice", "password123");

    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .insert_header(common::csrf_header_for(&alice_access))
            .set_json(json!({ "new_email": "reserved@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    flush_mail_until(&state, &mailbox, 1).await;
    let token = token_from_message(&mailbox.last_message().expect("email change mail"));

    // The pending address resolves no login, even with the requester's password.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "identifier": "reserved@example.com", "password": "password123" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 401);

    // The pending address resolves no password-reset request either: uniform answer, no mail.
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/password/reset/request")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({ "email": "reserved@example.com" }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert_eq!(
        mailbox.messages().len(),
        1,
        "only the email-change link was mailed"
    );
    assert!(
        !mailbox
            .messages()
            .iter()
            .any(|message| message.text_body.contains("/reset-password#token=")),
        "no reset mail goes to a pending address"
    );

    // Registration still succeeds and takes ownership; A's confirmation then chooses another.
    let resp = test::call_service(
        &app,
        register_request("bobby", "reserved@example.com", "password123"),
    )
    .await;
    assert_eq!(resp.status(), 201);
    let _ = login_user!(app, "reserved@example.com", "password123");
    let resp = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/confirm")
            .insert_header(("Cookie", common::access_cookie_header(&alice_access)))
            .insert_header(common::csrf_header_for(&alice_access))
            .set_json(json!({ "token": token }))
            .to_request(),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"], "choose_another");
}

#[actix_web::test]
async fn concurrent_registrations_for_one_address_let_exactly_one_win() {
    let (state, _mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    let first = test::call_service(
        &app,
        register_request("racer_one", "race@example.com", "password123"),
    );
    let second = test::call_service(
        &app,
        register_request("racer_two", "race@example.com", "password123"),
    );
    let (first, second) = tokio::join!(first, second);
    let loser_body: Value = match (first.status().as_u16(), second.status().as_u16()) {
        (201, 400) => test::read_body_json(second).await,
        (400, 201) => test::read_body_json(first).await,
        (first, second) => {
            panic!("exactly one registration must succeed: got {first} and {second}")
        }
    };
    assert_eq!(loser_body["code"], "auth.identifier_exists");
    let owner = aster_drive::db::repository::user_repo::find_by_email(
        state.writer_db(),
        state.account_store(),
        "race@example.com",
    )
    .await
    .unwrap()
    .expect("the winner owns the address");
    assert!(matches!(owner.username.as_str(), "racer_one" | "racer_two"));
}

#[actix_web::test]
async fn concurrent_email_change_confirmations_let_exactly_one_win() {
    let (state, mailbox) = fixture().await;
    let app = create_test_app!(state.clone());
    local::create_user_by_admin(&state, "bobby", "bobby@example.com", "password123", false)
        .await
        .unwrap();
    let (alice_access, _) = login_user!(app, "alice", "password123");
    let (bob_access, _) = login_user!(app, "bobby", "password123");

    let request_change = |access: &str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change")
            .insert_header(("Cookie", common::access_cookie_header(access)))
            .insert_header(common::csrf_header_for(access))
            .set_json(json!({ "new_email": "race-target@example.com" }))
            .to_request()
    };
    let resp = test::call_service(&app, request_change(&alice_access)).await;
    assert_eq!(resp.status(), 200);
    flush_mail_until(&state, &mailbox, 1).await;
    let alice_token = token_from_message(&mailbox.last_message().expect("alice email change"));
    clear_flow_allowances(&state).await;
    let resp = test::call_service(&app, request_change(&bob_access)).await;
    assert_eq!(resp.status(), 200);
    flush_mail_until(&state, &mailbox, 2).await;
    let bob_token = token_from_message(&mailbox.last_message().expect("bob email change"));

    let confirm = |access: &str, token: &str| {
        test::TestRequest::post()
            .uri("/api/v1/auth/email/change/confirm")
            .insert_header(("Cookie", common::access_cookie_header(access)))
            .insert_header(common::csrf_header_for(access))
            .set_json(json!({ "token": token }))
            .to_request()
    };
    let (alice_resp, bob_resp) = tokio::join!(
        test::call_service(&app, confirm(&alice_access, &alice_token)),
        test::call_service(&app, confirm(&bob_access, &bob_token)),
    );
    assert_eq!(alice_resp.status(), 200);
    assert_eq!(bob_resp.status(), 200);
    let alice_body: Value = test::read_body_json(alice_resp).await;
    let bob_body: Value = test::read_body_json(bob_resp).await;
    let outcomes = [alice_body["data"].as_str(), bob_body["data"].as_str()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == Some("changed"))
            .count(),
        1,
        "exactly one confirmation changes the address: {outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == Some("choose_another"))
            .count(),
        1,
        "the loser chooses another address: {outcomes:?}"
    );

    let alice = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "alice",
    )
    .await
    .unwrap()
    .expect("alice should exist");
    let bobby = aster_drive::db::repository::user_repo::find_by_username(
        state.writer_db(),
        state.account_store(),
        "bobby",
    )
    .await
    .unwrap()
    .expect("bobby should exist");
    let (winner, loser) = if outcomes[0] == Some("changed") {
        (&alice, &bobby)
    } else {
        (&bobby, &alice)
    };
    assert_eq!(winner.email, "race-target@example.com");
    assert_ne!(loser.email, "race-target@example.com");
}

#[actix_web::test]
async fn normalized_email_variants_collide_as_one_address() {
    let (state, _mailbox) = fixture().await;
    let app = create_test_app!(state.clone());

    let resp = test::call_service(
        &app,
        register_request("mixed_case", "  Mixed.Case@Example.COM ", "password123"),
    )
    .await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["email"], "mixed.case@example.com");

    let resp = test::call_service(
        &app,
        register_request("other_case", "MIXED.CASE@example.com", "password123"),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.identifier_exists");
}
