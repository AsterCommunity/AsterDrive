//! 集成测试：`identity_conflicts`。
//!
//! Account identity collisions keep the precise code internally and collapse to
//! `auth.identifier_exists` for clients, whether the pre-check or the database catches them.
//! Row triggers stand in for a concurrent writer: they land the colliding row between the
//! pre-check and the INSERT inside the same statement, so the conflict paths run on SQLite too.

use crate::common;

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::user_repo::{self, IdentityConflict};
use aster_drive::errors::AsterError;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use aster_drive_model::entities::{contact_verification_token, user};
use aster_drive_model::types::{VerificationChannel, VerificationPurpose};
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

/// Seeds an unconsumed token whose deletion re-creates it under `raced-token-hash`, the way a
/// concurrent request lands its token between this request's DELETE and INSERT.
async fn seed_token_recreated_on_delete(
    state: &PrimaryAppState,
    user_id: i64,
    purpose: VerificationPurpose,
    target: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
) {
    // Created long ago, so the cooldown pre-checks let the request through.
    let created_at = chrono::Utc::now() - chrono::Duration::days(1);
    contact_verification_token::ActiveModel {
        user_id: Set(user_id),
        channel: Set(VerificationChannel::Email),
        purpose: Set(purpose),
        target: Set(target.to_string()),
        token_hash: Set("seed-token-hash".to_string()),
        expires_at: Set(expires_at),
        consumed_at: Set(None),
        created_at: Set(created_at),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    common::install_row_trigger(
        state.writer_db(),
        "recreate_contact_token",
        "AFTER DELETE",
        "contact_verification_tokens",
        "OLD.token_hash = 'seed-token-hash'",
        "INSERT INTO contact_verification_tokens \
         (user_id, channel, purpose, target, token_hash, expires_at, consumed_at, created_at) \
         VALUES (OLD.user_id, OLD.channel, OLD.purpose, OLD.target, 'raced-token-hash', \
         OLD.expires_at, NULL, OLD.created_at)",
    )
    .await;
}

async fn token_hashes(state: &PrimaryAppState, user_id: i64) -> Vec<String> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

    contact_verification_token::Entity::find()
        .filter(contact_verification_token::Column::UserId.eq(user_id))
        .order_by_asc(contact_verification_token::Column::Id)
        .all(state.writer_db())
        .await
        .unwrap()
        .into_iter()
        .map(|token| token.token_hash)
        .collect()
}

fn same_table_triggers_supported(state: &PrimaryAppState) -> bool {
    // PostgreSQL and MySQL also cover these paths with real races in `user_management`.
    state.writer_db().get_database_backend() != DbBackend::MySql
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
    if !same_table_triggers_supported(&state) {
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
    if !same_table_triggers_supported(&state) {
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

/// Another request lands an active token between this request's DELETE and INSERT; the
/// conflict is the cooldown outcome and the other request's token survives.
#[actix_web::test]
async fn password_reset_losing_the_active_token_reports_the_active_request() {
    let state = identity_fixture().await;
    if !same_table_triggers_supported(&state) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::PasswordReset,
        &alice.email,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await;

    let result = local::request_password_reset(&state, "alice@example.com")
        .await
        .expect("a concurrent active request is the cooldown outcome");
    assert_eq!(result.user.map(|user| user.id), Some(alice.id));
    assert_eq!(token_hashes(&state, alice.id).await, ["seed-token-hash"]);
}

/// The conflicting token is not active (it already expired), so the unique violation is not
/// the cooldown outcome and passes through as a database error.
#[actix_web::test]
async fn password_reset_unique_conflict_without_an_active_token_passes_through() {
    let state = identity_fixture().await;
    if !same_table_triggers_supported(&state) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::PasswordReset,
        &alice.email,
        chrono::Utc::now() - chrono::Duration::minutes(1),
    )
    .await;

    let error = local::request_password_reset(&state, "alice@example.com")
        .await
        .expect_err("an expired conflicting token is not an active request");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
}

#[actix_web::test]
async fn password_reset_non_unique_token_failure_passes_through() {
    let state = identity_fixture().await;
    common::install_row_trigger(
        state.writer_db(),
        "fail_token_insert",
        "BEFORE INSERT",
        "contact_verification_tokens",
        "NEW.target = 'alice@example.com'",
        common::injected_trigger_failure(state.writer_db()),
    )
    .await;

    let error = local::request_password_reset(&state, "alice@example.com")
        .await
        .expect_err("the token insert failed");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::DatabaseError,
        "{error:?}"
    );
}

#[actix_web::test]
async fn email_change_losing_the_active_token_reports_the_active_request() {
    let state = identity_fixture().await;
    if !same_table_triggers_supported(&state) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::ContactChange,
        "alice-next@example.com",
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await;

    // A fresh request surfaces the active request as a rate limit.
    let error = local::request_email_change(&state, alice.id, "alice-next@example.com")
        .await
        .expect_err("a concurrent active request rejects the email change request");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::RateLimited,
        "{error:?}"
    );
    assert_eq!(token_hashes(&state, alice.id).await, ["seed-token-hash"]);

    // A resend skips silently instead.
    let mut pending = alice.into_active_model();
    pending.pending_email = Set(Some("alice-next@example.com".to_string()));
    let alice = pending.update(state.writer_db()).await.unwrap();
    assert_eq!(
        local::resend_email_change(&state, alice.id).await.unwrap(),
        None
    );
    assert_eq!(token_hashes(&state, alice.id).await, ["seed-token-hash"]);
}

#[actix_web::test]
async fn register_activation_resend_losing_the_active_token_reports_cooldown() {
    let state = identity_fixture().await;
    if !same_table_triggers_supported(&state) {
        return;
    }
    let alice = user_repo::find_by_username(state.writer_db(), "alice")
        .await
        .unwrap()
        .unwrap();
    let mut pending: user::ActiveModel = alice.clone().into_active_model();
    pending.email_verified_at = Set(None);
    pending.update(state.writer_db()).await.unwrap();
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::RegisterActivation,
        &alice.email,
        chrono::Utc::now() + chrono::Duration::hours(1),
    )
    .await;

    assert_eq!(
        local::resend_register_activation(&state, "alice")
            .await
            .unwrap(),
        local::RegisterActivationResendOutcome::Cooldown
    );
    assert_eq!(token_hashes(&state, alice.id).await, ["seed-token-hash"]);
}

/// Another account takes the address as its pending email between the availability check and
/// this account's pending-email write.
#[actix_web::test]
async fn email_change_request_losing_the_pending_email_reports_the_email() {
    let state = identity_fixture().await;
    if !same_table_triggers_supported(&state) {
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
    if !same_table_triggers_supported(&state) {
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
        state.writer_db(),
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
