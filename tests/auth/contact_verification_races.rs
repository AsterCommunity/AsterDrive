//! 集成测试：`contact_verification_races`。
//!
//! Contact verification issuance decides eligibility and the cooldown on the locked user row,
//! and a token insert that still loses the single-active-token index reports the active
//! request. Writes that land between a request's first read and its row lock are scheduled
//! through the one-connection writer pool; row triggers land a token between the request's
//! DELETE and INSERT.

use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::user_repo;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use aster_drive_model::entities::{contact_verification_token, user};
use aster_drive_model::types::{UserStatus, VerificationChannel, VerificationPurpose};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};

/// Admin plus `alice` and `bobby`, admin-created (verified, token-free) accounts.
async fn fixture() -> PrimaryAppState {
    let state = common::setup().await;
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

async fn alice_address_owner(state: &PrimaryAppState) -> user::Model {
    user_repo::find_by_email(state.writer_db(), "alice@example.com")
        .await
        .unwrap()
        .expect("fixture account should exist")
}

/// Gives `alice@example.com` to `bobby`. Had the interleaved write run before the request's
/// first read, the request would act on `bobby`, so the tests also prove the ordering.
async fn hand_alice_address_to_bobby(state: &PrimaryAppState) {
    let mut bobby = user_repo::find_by_username(state.writer_db(), "bobby")
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    bobby.email = Set("alice@example.com".to_string());
    bobby.update(state.writer_db()).await.unwrap();
}

/// Runs `write` right after `operation`'s first query on the one-connection writer pool
/// (`common::setup` uses one connection on every backend). Both queue behind a held
/// transaction and the fair pool serves waiters in order: `operation` reads, `write`
/// commits, and only then does `operation` get the connection back to lock the row.
async fn run_with_write_after_first_query<T>(
    state: &PrimaryAppState,
    operation: impl Future<Output = T>,
    write: impl Future<Output = ()>,
) -> T {
    let blocker = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let (result, (), ()) = tokio::join!(operation, write, async {
        aster_forge_db::transaction::commit(blocker).await.unwrap();
    });
    result
}

async fn update_alice(state: &PrimaryAppState, change: impl FnOnce(&mut user::ActiveModel)) {
    let mut active = alice_address_owner(state).await.into_active_model();
    change(&mut active);
    active.update(state.writer_db()).await.unwrap();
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
    let created_at = SystemClock.now() - chrono::Duration::days(1);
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

/// Another request lands an active token between this request's DELETE and INSERT; the
/// conflict is the cooldown outcome and the other request's token survives.
#[actix_web::test]
async fn password_reset_losing_the_active_token_reports_the_active_request() {
    let state = fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = alice_address_owner(&state).await;
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::PasswordReset,
        &alice.email,
        SystemClock.now() + chrono::Duration::hours(1),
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
    let state = fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = alice_address_owner(&state).await;
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::PasswordReset,
        &alice.email,
        SystemClock.now() - chrono::Duration::minutes(1),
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
    let state = fixture().await;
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
    let state = fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = alice_address_owner(&state).await;
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::ContactChange,
        "alice-next@example.com",
        SystemClock.now() + chrono::Duration::hours(1),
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
    let state = fixture().await;
    if !common::supports_same_table_triggers(state.writer_db()) {
        return;
    }
    let alice = alice_address_owner(&state).await;
    let mut pending: user::ActiveModel = alice.clone().into_active_model();
    pending.email_verified_at = Set(None);
    pending.update(state.writer_db()).await.unwrap();
    seed_token_recreated_on_delete(
        &state,
        alice.id,
        VerificationPurpose::RegisterActivation,
        &alice.email,
        SystemClock.now() + chrono::Duration::hours(1),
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

/// The account's email changes between the lookup by address and the row lock: the reset is
/// not issued for an address the account no longer owns.
#[actix_web::test]
async fn password_reset_skips_an_account_whose_email_changed_before_the_lock() {
    let state = fixture().await;
    let alice = alice_address_owner(&state).await;

    let result = run_with_write_after_first_query(
        &state,
        local::request_password_reset(&state, "alice@example.com"),
        async {
            let mut active = alice.clone().into_active_model();
            active.email = Set("alice-moved@example.com".to_string());
            active.update(state.writer_db()).await.unwrap();
            hand_alice_address_to_bobby(&state).await;
        },
    )
    .await
    .unwrap();

    assert!(result.user.is_none());
    assert!(token_hashes(&state, alice.id).await.is_empty());
    let bobby = alice_address_owner(&state).await;
    assert_eq!(bobby.username, "bobby");
    assert!(token_hashes(&state, bobby.id).await.is_empty());
}

#[actix_web::test]
async fn password_reset_skips_an_account_deleted_before_the_lock() {
    let state = fixture().await;
    let alice = alice_address_owner(&state).await;

    let result = run_with_write_after_first_query(
        &state,
        local::request_password_reset(&state, "alice@example.com"),
        async {
            user::Entity::delete_by_id(alice.id)
                .exec(state.writer_db())
                .await
                .unwrap();
            hand_alice_address_to_bobby(&state).await;
        },
    )
    .await
    .unwrap();

    assert!(result.user.is_none());
    assert!(
        token_hashes(&state, alice_address_owner(&state).await.id)
            .await
            .is_empty()
    );
}

/// The pending email changes between the resend's first read and the row lock: the resend is
/// a raced-away request, not a mail to the replaced address.
#[actix_web::test]
async fn email_change_resend_skips_a_pending_email_changed_before_the_lock() {
    let state = fixture().await;
    update_alice(&state, |active| {
        active.pending_email = Set(Some("alice-next@example.com".to_string()));
    })
    .await;
    let alice = alice_address_owner(&state).await;

    let result = run_with_write_after_first_query(
        &state,
        local::resend_email_change(&state, alice.id),
        async {
            let mut active = alice.clone().into_active_model();
            active.pending_email = Set(Some("alice-other@example.com".to_string()));
            active.update(state.writer_db()).await.unwrap();
        },
    )
    .await
    .unwrap();

    assert_eq!(result, None);
    assert!(token_hashes(&state, alice.id).await.is_empty());
}

/// The account is activated or disabled between the resend's first read and the row lock;
/// the locked row decides the outcome.
#[actix_web::test]
async fn register_activation_resend_rechecks_the_account_on_the_locked_row() {
    let state = fixture().await;
    let cases = [
        (
            UserStatus::Active,
            true,
            local::RegisterActivationResendOutcome::AlreadyActive,
        ),
        (
            UserStatus::Disabled,
            false,
            local::RegisterActivationResendOutcome::AccountDisabled,
        ),
    ];

    for (status, verified, expected) in cases {
        update_alice(&state, |active| {
            active.username = Set("alice".to_string());
            active.status = Set(UserStatus::Active);
            active.email_verified_at = Set(None);
        })
        .await;
        let alice = alice_address_owner(&state).await;

        let outcome = run_with_write_after_first_query(
            &state,
            local::resend_register_activation(&state, "alice"),
            async {
                let mut active = alice.clone().into_active_model();
                active.status = Set(status);
                active.email_verified_at = Set(verified.then(chrono::Utc::now));
                // Looked up by this name first, the request would otherwise find no account.
                active.username = Set("alicerenamed".to_string());
                active.update(state.writer_db()).await.unwrap();
            },
        )
        .await
        .unwrap();

        assert_eq!(outcome, expected);
        assert!(token_hashes(&state, alice.id).await.is_empty());
    }
}
