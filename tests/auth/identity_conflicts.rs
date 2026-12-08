//! 集成测试：`identity_conflicts`。
//!
//! Account identity collisions keep the precise code internally and collapse to
//! `auth.identifier_exists` for clients, whether the pre-check or the database catches them.
//! Row triggers stand in for a concurrent writer: they land the colliding row between the
//! pre-check and the write inside the same statement, so the conflict paths run on SQLite too.

use crate::common;

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::user_repo::{self, IdentityConflict};
use aster_drive::errors::AsterError;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Set};
use serde_json::Value;

/// Admin plus two verified accounts (admin-created, so no activation token is pending);
/// `bobby` also has a pending email change.
async fn identity_fixture() -> PrimaryAppState {
    let state = common::setup().await;
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    local::create_user_by_admin(&state, "alice", "alice@example.com", "password123", false)
        .await
        .unwrap();
    let bob = local::create_user_by_admin(&state, "bobby", "bob@example.com", "password123", false)
        .await
        .unwrap();
    let mut bob = user_repo::find_by_id(state.writer_db(), bob.id)
        .await
        .unwrap()
        .into_active_model();
    bob.pending_email = Set(Some("bob-next@example.com".to_string()));
    bob.update(state.writer_db()).await.unwrap();
    state
}

fn assert_identity_conflict(error: &AsterError, precise: ApiErrorCode) {
    assert_eq!(error.api_error_code(), precise, "{error:?}");
    assert_eq!(
        error.client_api_error_code(),
        ApiErrorCode::AuthIdentifierExists,
        "{error:?}"
    );
}

async fn register_status<S, B, E>(app: &S, username: &str, email: &str) -> (u16, Value)
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": username,
            "email": email,
            "password": "password123",
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    let status = resp.status().as_u16();
    let body: Value = test::read_body_json(resp).await;
    (status, body)
}

#[actix_web::test]
async fn find_identity_conflict_reports_the_committed_identity_a_new_account_collides_with() {
    let state = identity_fixture().await;
    let db = state.writer_db();
    let cases = [
        ("carol", "carol@example.com", None),
        (
            "alice",
            "carol@example.com",
            Some(IdentityConflict::Username),
        ),
        ("carol", "alice@example.com", Some(IdentityConflict::Email)),
        // A pending email change reserves nothing (#809).
        ("carol", "bob-next@example.com", None),
        // Username wins when the username and the email belong to different accounts.
        ("alice", "bob@example.com", Some(IdentityConflict::Username)),
        (
            "alice",
            "alice@example.com",
            Some(IdentityConflict::Username),
        ),
        // Lookups are exact; callers pass normalized values.
        ("alic", "alice@example.co", None),
    ];

    for (username, email, expected) in cases {
        assert_eq!(
            user_repo::find_identity_conflict(db, username, email)
                .await
                .unwrap(),
            expected,
            "{username} / {email}"
        );
    }
    // Inside a transaction PostgreSQL and MySQL take a shared lock on the match. The fixture
    // pool has one connection, so the transaction runs after the plain lookups.
    let txn = aster_forge_db::transaction::begin(db).await.unwrap();
    for (username, email, expected) in cases {
        assert_eq!(
            user_repo::find_identity_conflict(&txn, username, email)
                .await
                .unwrap(),
            expected,
            "{username} / {email} in a transaction"
        );
    }
    aster_forge_db::transaction::commit(txn).await.unwrap();
}

#[actix_web::test]
async fn find_identity_conflict_compares_canonical_values_byte_for_byte_on_every_backend() {
    let state = identity_fixture().await;
    let db = state.writer_db();
    // The columns are byte-exact on every backend (MySQL's became `utf8mb4_0900_bin`): callers
    // pass canonical values, and another spelling is another value.
    assert_eq!(
        user_repo::find_identity_conflict(db, "ALICE", "carol@example.com")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        user_repo::find_identity_conflict(db, "carol", "ALICE@example.com")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        user_repo::find_identity_conflict(db, "alice", "carol@example.com")
            .await
            .unwrap(),
        Some(IdentityConflict::Username)
    );
}

#[actix_web::test]
async fn registration_pre_check_rejects_every_identity_collision_with_the_precise_code() {
    let state = identity_fixture().await;
    let cases = [
        (
            "alice",
            "carol@example.com",
            ApiErrorCode::AuthUsernameExists,
        ),
        // Usernames are trimmed before the lookup.
        (
            "  alice  ",
            "carol@example.com",
            ApiErrorCode::AuthUsernameExists,
        ),
        ("carol", "alice@example.com", ApiErrorCode::AuthEmailExists),
        // Emails are trimmed and lowercased before the lookup.
        (
            "carol",
            " ALICE@Example.COM ",
            ApiErrorCode::AuthEmailExists,
        ),
        // Both fields taken by different accounts: the username is reported.
        ("alice", "bob@example.com", ApiErrorCode::AuthUsernameExists),
    ];

    for (username, email, precise) in cases {
        let error = local::register(&state, username, email, "password123")
            .await
            .expect_err("a colliding registration must fail");
        assert_identity_conflict(&error, precise);
    }
    // bobby's pending email change reserves nothing (#809): the first account created with the
    // address owns it, and every later one collides.
    local::register(&state, "carol", "bob-next@example.com", "password123")
        .await
        .expect("a pending email change does not hold the address");
    let registered = local::register(&state, "david", "bob-next@example.com", "password123")
        .await
        .expect_err("the address has an owner now");
    assert_identity_conflict(&registered, ApiErrorCode::AuthEmailExists);
    // Admin-created accounts go through the same pre-check.
    let created = local::create_user_by_admin(
        &state,
        "david",
        "bob-next@example.com",
        "password123",
        false,
    )
    .await
    .expect_err("an admin-created account must not take an owned address");
    assert_identity_conflict(&created, ApiErrorCode::AuthEmailExists);
}

#[actix_web::test]
async fn registration_identifier_boundaries_are_validated_before_conflicts() {
    let state = identity_fixture().await;
    let longest = "a".repeat(16);
    local::register(&state, &longest, "longest@example.com", "password123")
        .await
        .unwrap();

    let error = local::register(&state, &longest, "other@example.com", "password123")
        .await
        .expect_err("the longest username collides like any other");
    assert_identity_conflict(&error, ApiErrorCode::AuthUsernameExists);

    for (username, email) in [
        ("", "empty@example.com"),
        ("    ", "blank@example.com"),
        (&"a".repeat(17), "toolong@example.com"),
        ("carol", "   "),
    ] {
        let error = local::register(&state, username, email, "password123")
            .await
            .expect_err("invalid identifiers must be rejected");
        assert_eq!(
            error.api_error_code(),
            ApiErrorCode::BadRequest,
            "{username:?} / {email:?}: {error:?}"
        );
    }
}

#[actix_web::test]
async fn registration_username_case_variant_is_the_same_username() {
    let state = identity_fixture().await;
    let result = local::register(&state, "Alice", "carol@example.com", "password123").await;

    assert_identity_conflict(
        &result.expect_err("usernames are canonicalized before the insert"),
        ApiErrorCode::AuthUsernameExists,
    );
}

#[actix_web::test]
async fn registration_conflict_responses_do_not_reveal_the_colliding_field() {
    let state = identity_fixture().await;
    let app = create_test_app!(state);
    // A pending email change reserves nothing (#809): bobby's pending address registers like a
    // free one.
    let (status, body) = register_status(&app, "carol", "bob-next@example.com").await;
    assert_eq!(status, 201, "{body}");

    for (username, email) in [
        ("alice", "david@example.com"),
        ("david", "alice@example.com"),
        ("david", "bob-next@example.com"),
    ] {
        let (status, body) = register_status(&app, username, email).await;
        assert_eq!(status, 400, "{username} / {email}: {body}");
        assert_eq!(body["code"], "auth.identifier_exists", "{body}");
        assert_eq!(body["msg"], "username or email already exists", "{body}");
    }
}

/// The username is taken between the pre-check and the INSERT: the insert reports the
/// conflict and the follow-up lookup still names the field.
#[actix_web::test]
async fn registration_losing_the_username_at_insert_reports_the_username() {
    let state = identity_fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    common::install_row_trigger(
        state.writer_db(),
        "take_username",
        "BEFORE INSERT",
        "users",
        "NEW.username = 'racer'",
        "UPDATE users SET username = NEW.username WHERE username = 'alice'",
    )
    .await;

    let error = local::register(&state, "racer", "racer@example.com", "password123")
        .await
        .expect_err("the username was taken before the insert");
    assert_identity_conflict(&error, ApiErrorCode::AuthUsernameExists);
}

#[actix_web::test]
async fn registration_losing_the_email_at_insert_reports_the_email() {
    let state = identity_fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    common::install_row_trigger(
        state.writer_db(),
        "take_email",
        "BEFORE INSERT",
        "users",
        "NEW.email = 'racer@example.com'",
        "UPDATE users SET email = NEW.email WHERE username = 'alice'",
    )
    .await;

    let error = local::register(&state, "racer", "racer@example.com", "password123")
        .await
        .expect_err("the email was taken before the insert");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);

    // The HTTP response stays generic for this path too.
    let app = create_test_app!(state);
    let (status, body) = register_status(&app, "racer", "racer@example.com").await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "auth.identifier_exists", "{body}");
    assert_eq!(body["msg"], "username or email already exists", "{body}");
}

/// A unique index the pre-check does not know about rejects the insert. The lookup finds no
/// username or email match, so the conflict is still reported, just without naming a field.
#[actix_web::test]
async fn registration_conflict_on_an_unchecked_unique_index_reports_an_identifier_conflict() {
    let state = identity_fixture().await;
    // Every account gets the default quota: give the fixture accounts distinct quotas, so only
    // the next account collides (with the admin).
    for username in ["alice", "bobby"] {
        let account = user_repo::find_by_username(state.writer_db(), username)
            .await
            .unwrap()
            .unwrap();
        let quota = account.id + 1_000_000;
        let mut account = account.into_active_model();
        account.storage_quota = Set(quota);
        account.update(state.writer_db()).await.unwrap();
    }
    state
        .writer_db()
        .execute_unprepared("CREATE UNIQUE INDEX test_users_unique_quota ON users (storage_quota)")
        .await
        .unwrap();

    let error = local::register(&state, "carol", "carol@example.com", "password123")
        .await
        .expect_err("the insert collides on the extra unique index");
    assert_identity_conflict(&error, ApiErrorCode::AuthIdentifierExists);
    assert!(
        user_repo::find_by_username(state.writer_db(), "carol")
            .await
            .unwrap()
            .is_none()
    );
}

/// A unique violation raised by the INSERT statement itself (here from a trigger) is
/// classified as an identity conflict instead of surfacing as a database error.
#[actix_web::test]
async fn registration_unique_violation_from_the_insert_is_an_identity_conflict() {
    let state = identity_fixture().await;
    let db = state.writer_db();
    db.execute_unprepared("CREATE TABLE identity_probe (k INTEGER NOT NULL UNIQUE)")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO identity_probe (k) VALUES (1)")
        .await
        .unwrap();
    common::install_row_trigger(
        state.writer_db(),
        "probe_unique",
        "BEFORE INSERT",
        "users",
        "NEW.username = 'carol'",
        "INSERT INTO identity_probe (k) VALUES (1)",
    )
    .await;

    let error = local::register(&state, "carol", "carol@example.com", "password123")
        .await
        .expect_err("the insert raised a unique violation");
    assert_identity_conflict(&error, ApiErrorCode::AuthIdentifierExists);
}

#[actix_web::test]
async fn registration_non_unique_insert_failure_is_not_an_identity_conflict() {
    let state = identity_fixture().await;
    common::install_row_trigger(
        state.writer_db(),
        "fail_user_insert",
        "BEFORE INSERT",
        "users",
        "NEW.username = 'carol'",
        common::injected_trigger_failure(state.writer_db()),
    )
    .await;

    let error = local::register(&state, "carol", "carol@example.com", "password123")
        .await
        .expect_err("the insert failed");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
    assert_eq!(
        error.client_api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
}

/// Another account takes the address as its email between the confirmation's availability
/// check and the email write.
#[actix_web::test]
async fn email_change_confirmation_losing_the_email_reports_the_email() {
    let state = identity_fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    local::request_email_change(&state, alice.id, "alice-next@example.com")
        .await
        .unwrap();
    common::flush_mail_outbox(&state).await;
    let token = common::extract_verification_token_from_mail_sender(&state.mail_sender)
        .expect("the email change confirmation should be sent");
    common::install_row_trigger(
        state.writer_db(),
        "take_email",
        "BEFORE UPDATE",
        "users",
        "OLD.username = 'alice' AND NEW.email = 'alice-next@example.com'",
        "UPDATE users SET email = NEW.email WHERE username = 'bobby'",
    )
    .await;

    let error = local::confirm_contact_verification(&state, &token)
        .await
        .expect_err("the email was taken before the write");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
}

/// Admin plus `alice` and `bobby` created through the services, with a one-second send
/// cooldown so one test can request an address twice. `pool_size` leaves room for concurrent
/// transactions.
async fn ownership_fixture(pool_size: u32) -> PrimaryAppState {
    let state = common::setup_with_pool_size(pool_size).await;
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    for (username, email) in [("alice", "alice@example.com"), ("bobby", "bob@example.com")] {
        local::create_user_by_admin(&state, username, email, "password123", false)
            .await
            .unwrap();
    }
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::definitions::AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS_KEY,
        "1",
    ));
    state
}

async fn find_user(
    state: &PrimaryAppState,
    username: &str,
) -> Option<aster_drive_model::entities::user::Model> {
    user_repo::find_by_username(state.writer_db(), username)
        .await
        .unwrap()
}

/// The confirmation link mailed to `address`, after the worker and the outbox ran.
async fn confirmation_link_to(state: &PrimaryAppState, address: &str) -> String {
    common::flush_mail_outbox(state).await;
    let sender = aster_forge_mail::memory_sender_ref(&state.mail_sender)
        .expect("memory mail sender should be available in tests");
    sender
        .messages()
        .iter()
        .rev()
        .filter(|message| message.to.address == address)
        .find_map(|message| {
            common::extract_token_from_mail_message(
                message,
                "/api/v1/auth/contact-verification/confirm?token=",
            )
        })
        .expect("a confirmation link should be mailed to the address")
}

/// A pending change reserves nothing: another account registers the address meanwhile, and the
/// pending change's confirmation then fails without changing anything.
#[actix_web::test]
async fn a_pending_email_change_reserves_nothing() {
    let state = ownership_fixture(1).await;
    let alice = find_user(&state, "alice").await.unwrap();

    local::request_email_change(&state, alice.id, "contested@example.com")
        .await
        .unwrap();
    let alice = find_user(&state, "alice").await.unwrap();
    assert_eq!(
        alice.pending_email.as_deref(),
        Some("contested@example.com")
    );
    let link = confirmation_link_to(&state, "contested@example.com").await;
    local::register(&state, "carol", "contested@example.com", "password123")
        .await
        .expect("a pending change does not hold the address");

    let error = local::confirm_contact_verification(&state, &link)
        .await
        .expect_err("the address is owned by the account that confirmed it first");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
    let alice = find_user(&state, "alice").await.unwrap();
    assert_eq!(alice.email, "alice@example.com");
    // The confirmation rolled back: the pending address is still shown.
    assert_eq!(
        alice.pending_email.as_deref(),
        Some("contested@example.com")
    );
}

/// Two accounts confirm the same address at once: the unique index on the confirmed address
/// lets exactly one of them own it, on every backend.
#[actix_web::test]
async fn concurrent_confirmations_of_one_address_have_exactly_one_winner() {
    let state = ownership_fixture(4).await;
    let alice = find_user(&state, "alice").await.unwrap();
    let bobby = find_user(&state, "bobby").await.unwrap();

    local::request_email_change(&state, alice.id, "contested@example.com")
        .await
        .unwrap();
    let alice_link = confirmation_link_to(&state, "contested@example.com").await;
    // The address's send cooldown is shared by every account.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    local::request_email_change(&state, bobby.id, "contested@example.com")
        .await
        .unwrap();
    let bobby_link = confirmation_link_to(&state, "contested@example.com").await;
    assert_ne!(alice_link, bobby_link);

    let (alice_result, bobby_result) = tokio::join!(
        local::confirm_contact_verification(&state, &alice_link),
        local::confirm_contact_verification(&state, &bobby_link),
    );

    let (winner, loser) = match (alice_result, bobby_result) {
        (Ok(_), Err(error)) => ("alice", error),
        (Err(error), Ok(_)) => ("bobby", error),
        outcome => panic!("exactly one confirmation must win: {outcome:?}"),
    };
    assert_identity_conflict(&loser, ApiErrorCode::AuthEmailExists);
    assert_eq!(
        find_user(&state, winner).await.unwrap().email,
        "contested@example.com"
    );
    let owners = [
        find_user(&state, "alice").await.unwrap(),
        find_user(&state, "bobby").await.unwrap(),
    ];
    assert_eq!(
        owners
            .iter()
            .filter(|user| user.email == "contested@example.com")
            .count(),
        1
    );
}

/// Requesting an address another account owns answers like any other request; the address gets
/// a notice instead of a link, and the requester's earlier link is revoked.
#[actix_web::test]
async fn an_email_change_to_an_owned_address_mails_a_notice_and_no_link() {
    let state = ownership_fixture(1).await;
    let alice = find_user(&state, "alice").await.unwrap();
    local::request_email_change(&state, alice.id, "alice-next@example.com")
        .await
        .unwrap();
    let earlier = confirmation_link_to(&state, "alice-next@example.com").await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    local::request_email_change(&state, alice.id, "bob@example.com")
        .await
        .expect("the answer does not reveal that the address is registered");
    let alice = find_user(&state, "alice").await.unwrap();
    assert_eq!(alice.pending_email.as_deref(), Some("bob@example.com"));
    common::flush_mail_outbox(&state).await;

    let sender = aster_forge_mail::memory_sender_ref(&state.mail_sender)
        .expect("memory mail sender should be available in tests");
    let notice = sender
        .last_message()
        .expect("the owned address is notified");
    assert_eq!(notice.to.address, "bob@example.com");
    assert!(
        common::extract_token_from_mail_message(
            &notice,
            "/api/v1/auth/contact-verification/confirm?token=",
        )
        .is_none(),
        "the notice carries no link"
    );
    assert!(
        local::confirm_contact_verification(&state, &earlier)
            .await
            .is_err(),
        "the account's earlier change link is revoked"
    );
}

/// Deleting an account revokes its outstanding links, so a link mailed before the deletion
/// never confirms anything for an account that later gets the same id.
#[actix_web::test]
async fn deleting_an_account_revokes_its_links() {
    let state = ownership_fixture(1).await;
    let bobby = find_user(&state, "bobby").await.unwrap();
    local::request_email_change(&state, bobby.id, "bob-next@example.com")
        .await
        .unwrap();
    let link = confirmation_link_to(&state, "bob-next@example.com").await;

    aster_drive::services::user::account::force_delete(&state, bobby.id)
        .await
        .unwrap();

    assert!(
        local::confirm_contact_verification(&state, &link)
            .await
            .is_err()
    );
    assert!(common::stored_verification_links(&state).await.is_empty());
}

/// Identities are stored canonical (lowercased) and searched case-insensitively on every
/// backend; on MySQL the byte-exact columns need the keyword lowercased before the full-text
/// match.
#[actix_web::test]
async fn a_mixed_case_keyword_finds_a_canonical_identity() {
    let state = ownership_fixture(1).await;
    local::create_user_by_admin(
        &state,
        "MixedCase",
        "Mixed.Case@Example.com",
        "password123",
        false,
    )
    .await
    .unwrap();
    let stored = find_user(&state, "mixedcase")
        .await
        .expect("the username is stored lowercased");
    assert_eq!(stored.email, "mixed.case@example.com");

    for keyword in ["MIXEDCASE", "MixedCase", "Mixed.Case@EXAMPLE.com"] {
        let (users, total) = user_repo::find_paginated(
            state.writer_db(),
            10,
            0,
            &user_repo::AdminUserListFilters {
                keyword: Some(keyword),
                role: None,
                status: None,
                sort_by: aster_drive::api::pagination::AdminUserSortBy::Id,
                sort_order: aster_forge_api::SortOrder::Asc,
            },
        )
        .await
        .unwrap();
        assert_eq!(total, 1, "{keyword}");
        assert_eq!(users[0].id, stored.id, "{keyword}");
    }
    // Lookups by identifier are canonical too.
    let error = local::register(&state, "MIXEDCASE", "other@example.com", "password123")
        .await
        .expect_err("usernames are case-insensitive");
    assert_identity_conflict(&error, ApiErrorCode::AuthUsernameExists);
}
