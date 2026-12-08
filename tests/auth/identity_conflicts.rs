//! 集成测试：`identity_conflicts`。
//!
//! Account identity collisions keep the precise code internally and collapse to
//! `auth.identifier_exists` for clients, whether the pre-check or the database catches them.
//! Row triggers stand in for a concurrent writer: they land the colliding row between the
//! pre-check and the write inside the same statement, so the conflict paths run on SQLite too.

use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::user_repo::{self, IdentityConflict};
use aster_drive::errors::AsterError;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DbBackend, IntoActiveModel, Set};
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
        // A pending email change reserves the address too.
        (
            "carol",
            "bob-next@example.com",
            Some(IdentityConflict::Email),
        ),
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
async fn find_identity_conflict_case_sensitivity_follows_the_database_collation() {
    let state = identity_fixture().await;
    let db = state.writer_db();
    // MySQL's default collation compares case-insensitively, like its unique index does.
    let folded = db.get_database_backend() == DbBackend::MySql;

    assert_eq!(
        user_repo::find_identity_conflict(db, "ALICE", "carol@example.com")
            .await
            .unwrap(),
        folded.then_some(IdentityConflict::Username)
    );
    assert_eq!(
        user_repo::find_identity_conflict(db, "carol", "ALICE@example.com")
            .await
            .unwrap(),
        folded.then_some(IdentityConflict::Email)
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
        // Another account's pending email change reserves the address.
        (
            "carol",
            "bob-next@example.com",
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
    // Admin-created accounts go through the same pre-check.
    let error = local::create_user_by_admin(
        &state,
        "carol",
        "bob-next@example.com",
        "password123",
        false,
    )
    .await
    .expect_err("an admin-created account must not take a pending email");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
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
async fn registration_username_case_variant_follows_the_database_collation() {
    let state = identity_fixture().await;
    let result = local::register(&state, "Alice", "carol@example.com", "password123").await;

    if state.writer_db().get_database_backend() == DbBackend::MySql {
        assert_identity_conflict(
            &result.expect_err("MySQL folds case"),
            ApiErrorCode::AuthUsernameExists,
        );
    } else {
        assert_eq!(result.unwrap().username, "Alice");
    }
}

#[actix_web::test]
async fn registration_conflict_responses_do_not_reveal_the_colliding_field() {
    let state = identity_fixture().await;
    let app = create_test_app!(state);

    for (username, email) in [
        ("alice", "carol@example.com"),
        ("carol", "alice@example.com"),
        ("carol", "bob-next@example.com"),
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

/// Another account takes the address as its pending email between the availability check and
/// this account's pending-email write.
#[actix_web::test]
async fn email_change_request_losing_the_pending_email_reports_the_email() {
    let state = identity_fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    // `OLD.username` keeps the trigger from firing again for the update it issues.
    common::install_row_trigger(
        state.writer_db(),
        "take_pending_email",
        "BEFORE UPDATE",
        "users",
        "OLD.username = 'alice' AND NEW.pending_email = 'contested@example.com'",
        "UPDATE users SET pending_email = NEW.pending_email WHERE username = 'bobby'",
    )
    .await;

    let error = local::request_email_change(&state, alice.id, "contested@example.com")
        .await
        .expect_err("the pending email was taken before the write");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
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
    let token = common::extract_verification_token_from_mail_sender_or_outbox(
        &state.forge_stores.mail_outbox,
        &state.mail_sender,
    )
    .await
    .expect("the email change confirmation should be queued");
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

/// Admin plus `alice` and `bobby` created through the services, so every address is claimed
/// (#791). `pool_size` leaves room for concurrent transactions and the lock-wait probe.
async fn claimed_fixture(pool_size: u32) -> PrimaryAppState {
    let state = common::setup_with_pool_size(pool_size).await;
    common::create_test_account(&state, "admin", "admin@example.com", "password123")
        .await
        .unwrap();
    for (username, email) in [("alice", "alice@example.com"), ("bobby", "bob@example.com")] {
        local::create_user_by_admin(&state, username, email, "password123", false)
            .await
            .unwrap();
    }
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

/// A registration and an email change for the same address race for real: the email change has
/// claimed the address and is held inside its transaction, the registration passes its pre-check
/// (the pending email is not committed yet) and blocks on the claim. Exactly one wins; the
/// registration reports the generic identity conflict and leaves no account behind.
#[actix_web::test]
async fn registration_racing_an_email_change_for_the_same_address_loses_to_the_claim() {
    use aster_drive_model::entities::contact_verification_token;
    use aster_drive_model::types::{VerificationChannel, VerificationPurpose};
    use aster_forge_db::lock::{LockedOne, LockingSelect};

    let state = claimed_fixture(5).await;
    let alice = find_user(&state, "alice").await.unwrap();
    // An earlier, still active change request. The email change replaces it after claiming the
    // address; holding its row keeps the email change's transaction open at that point.
    let seeded = contact_verification_token::ActiveModel {
        user_id: Set(alice.id),
        channel: Set(VerificationChannel::Email),
        purpose: Set(VerificationPurpose::ContactChange),
        target: Set("alice-old-request@example.com".to_string()),
        token_hash: Set("held-token-hash".to_string()),
        expires_at: Set(SystemClock.now() + chrono::Duration::hours(1)),
        consumed_at: Set(None),
        created_at: Set(SystemClock.now() - chrono::Duration::days(1)),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let blocker = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    use sea_orm::EntityTrait;
    let LockedOne::Found(_) = contact_verification_token::Entity::find_by_id(seeded.id)
        .one_for_update(&blocker)
        .await
        .unwrap()
    else {
        panic!("seeded token should be locked");
    };

    let (change_state, change_session) = common::contender(&state).await;
    let alice_id = alice.id;
    let mut change = tokio::spawn(async move {
        local::request_email_change(&change_state, alice_id, "contested@example.com").await
    });
    common::wait_for_lock_waiter(
        &state,
        change_session,
        &mut change,
        "the email change waits on the held change request",
    )
    .await;
    let (registration_state, registration_session) = common::contender(&state).await;
    let mut registration = tokio::spawn(async move {
        local::register(
            &registration_state,
            "racer",
            "contested@example.com",
            "password123",
        )
        .await
    });
    common::wait_for_lock_waiter(
        &state,
        registration_session,
        &mut registration,
        "the registration waits on the email change's claim",
    )
    .await;
    aster_forge_db::transaction::commit(blocker).await.unwrap();
    let change = change.await.expect("the email change task");
    let registration = registration.await.expect("the registration task");

    // SQLite serializes both on its single writer connection, so either may win there; on
    // PostgreSQL and MySQL the email change held the claim first.
    let concurrent = state.writer_db().get_database_backend() != DbBackend::Sqlite;
    match (change, registration) {
        (Ok(changed), Err(error)) => {
            assert_eq!(
                changed.pending_email.as_deref(),
                Some("contested@example.com")
            );
            assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
            assert!(find_user(&state, "racer").await.is_none());
        }
        (Err(error), Ok(registered)) if !concurrent => {
            assert_eq!(registered.email, "contested@example.com");
            assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
            assert_eq!(
                find_user(&state, "alice").await.unwrap().pending_email,
                None
            );
        }
        outcome => panic!("exactly one claim of the address must win: {outcome:?}"),
    }
}

/// The other order: a registration has claimed the address and not committed yet; an email
/// change requesting it passes its pre-check, blocks on the claim, and loses once the
/// registration commits.
#[actix_web::test]
async fn email_change_racing_a_registration_for_the_same_address_loses_to_the_claim() {
    use aster_drive::db::repository::user_email_claim_repo;
    use aster_drive_model::entities::user;
    use aster_drive_model::types::user::UserEmailClaimKind;
    use aster_drive_model::types::{UserRole, UserStatus};

    let state = claimed_fixture(4).await;
    let alice = find_user(&state, "alice").await.unwrap();
    // The registration's account row and email claim, in its still open transaction.
    let winner = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let now = SystemClock.now();
    let racer = user_repo::create(
        &winner,
        user::ActiveModel {
            username: Set("racer".to_string()),
            email: Set("contested@example.com".to_string()),
            password_hash: Set("x".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            must_change_password: Set(false),
            session_version: Set(1),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        user_email_claim_repo::insert_if_unclaimed(
            &winner,
            racer.id,
            "contested@example.com",
            UserEmailClaimKind::Email,
        )
        .await
        .unwrap()
    );

    let (change_state, change_session) = common::contender(&state).await;
    let alice_id = alice.id;
    let mut change = tokio::spawn(async move {
        local::request_email_change(&change_state, alice_id, "contested@example.com").await
    });
    common::wait_for_lock_waiter(
        &state,
        change_session,
        &mut change,
        "the email change waits on the registration's claim",
    )
    .await;
    aster_forge_db::transaction::commit(winner).await.unwrap();
    let change = change.await.expect("the email change task");

    let error = change.expect_err("the registration owns the address");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
    assert_eq!(
        find_user(&state, "alice").await.unwrap().pending_email,
        None
    );
    // The failed request queued no confirmation mail.
    assert_eq!(
        state.forge_stores.mail_outbox.count_active().await.unwrap(),
        0
    );
}

/// A pending change reserves its address until it is replaced or confirmed; confirming moves the
/// claim and frees the old address.
#[actix_web::test]
async fn email_claims_follow_requests_confirmations_and_account_deletion() {
    let state = claimed_fixture(1).await;
    let alice = find_user(&state, "alice").await.unwrap();

    local::request_email_change(&state, alice.id, "alice-first@example.com")
        .await
        .unwrap();
    let error = local::register(&state, "carol", "alice-first@example.com", "password123")
        .await
        .expect_err("a pending change reserves its address");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
    // A new request releases the previous pending address.
    local::request_email_change(&state, alice.id, "alice-second@example.com")
        .await
        .unwrap();
    let token = common::extract_verification_token_from_mail_sender_or_outbox(
        &state.forge_stores.mail_outbox,
        &state.mail_sender,
    )
    .await
    .expect("the confirmation should be queued");
    local::register(&state, "carol", "alice-first@example.com", "password123")
        .await
        .unwrap();

    local::confirm_contact_verification(&state, &token)
        .await
        .unwrap();
    assert_eq!(
        find_user(&state, "alice").await.unwrap().email,
        "alice-second@example.com"
    );
    // The confirmed address stays claimed, the old one is free.
    let error = local::register(&state, "dave", "alice-second@example.com", "password123")
        .await
        .expect_err("the confirmed address is claimed");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
    local::register(&state, "dave", "alice@example.com", "password123")
        .await
        .unwrap();

    // Deleting an account releases its claims.
    let bobby = find_user(&state, "bobby").await.unwrap();
    user_repo::delete(state.writer_db(), bobby.id)
        .await
        .unwrap();
    local::register(&state, "erin", "bob@example.com", "password123")
        .await
        .unwrap();
}

/// Confirmation re-validates on the claim: a change whose address is no longer held by this
/// account's pending claim (data from before the claims existed, or any other lost race) reports
/// the generic conflict and changes nothing, keeping the token unconsumed.
#[actix_web::test]
async fn email_change_confirmation_without_the_pending_claim_reports_the_conflict() {
    use aster_drive::db::repository::user_email_claim_repo;
    use aster_drive_model::entities::contact_verification_token;
    use aster_drive_model::types::user::UserEmailClaimKind;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

    let state = claimed_fixture(1).await;
    let alice = find_user(&state, "alice").await.unwrap();
    let bobby = find_user(&state, "bobby").await.unwrap();
    local::request_email_change(&state, alice.id, "contested@example.com")
        .await
        .unwrap();
    let token = common::extract_verification_token_from_mail_sender_or_outbox(
        &state.forge_stores.mail_outbox,
        &state.mail_sender,
    )
    .await
    .expect("the confirmation should be queued");
    // The address now belongs to another account's pending change.
    user_email_claim_repo::release(
        state.writer_db(),
        alice.id,
        UserEmailClaimKind::PendingEmail,
    )
    .await
    .unwrap();
    assert!(
        user_email_claim_repo::insert_if_unclaimed(
            state.writer_db(),
            bobby.id,
            "contested@example.com",
            UserEmailClaimKind::PendingEmail,
        )
        .await
        .unwrap()
    );

    let error = local::confirm_contact_verification(&state, &token)
        .await
        .expect_err("the address is not alice's to take");
    assert_identity_conflict(&error, ApiErrorCode::AuthEmailExists);
    assert_eq!(
        find_user(&state, "alice").await.unwrap().email,
        "alice@example.com"
    );
    let unconsumed = contact_verification_token::Entity::find()
        .filter(contact_verification_token::Column::UserId.eq(alice.id))
        .filter(contact_verification_token::Column::ConsumedAt.is_null())
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(unconsumed.len(), 1);
}
