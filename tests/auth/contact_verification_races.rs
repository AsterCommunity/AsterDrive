//! 集成测试：`contact_verification_races`。
//!
//! Account mail is requested and sent in two steps (#806): the request path records one
//! `auth_mail_requests` row for every input that passes validation, and the mail worker later
//! resolves the account and decides eligibility and the cooldown on the locked account row.
//! These tests pin the request path's uniformity and the worker's decisions when the account
//! changes between the request and the worker. Writes that land between the worker's first
//! read and its account lock are scheduled through the one-connection writer pool.

use crate::common;

use aster_drive::db::repository::user_repo;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::auth::local;
use aster_drive::services::ops::audit::AuditRequestInfo;
use aster_drive_model::entities::{auth_mail_request, user};
use aster_drive_model::types::UserStatus;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel,
    PaginatorTrait, Set,
};

const NO_REQUEST_INFO: AuditRequestInfo = AuditRequestInfo {
    ip_address: None,
    user_agent: None,
};

/// Admin plus `alice` and `bobby`, admin-created (verified, link-free) accounts.
async fn fixture() -> PrimaryAppState {
    fixture_with_pool_size(1).await
}

async fn fixture_with_pool_size(pool_size: u32) -> PrimaryAppState {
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

async fn find(db: &impl ConnectionTrait, username: &str) -> user::Model {
    user_repo::find_by_username(db, username)
        .await
        .unwrap()
        .expect("fixture account should exist")
}

async fn update(
    db: &impl ConnectionTrait,
    username: &str,
    change: impl FnOnce(&mut user::ActiveModel),
) {
    let mut active = find(db, username).await.into_active_model();
    change(&mut active);
    active.update(db).await.unwrap();
}

/// Runs `write` right after `operation`'s first query on the one-connection writer pool
/// (`common::setup` uses one connection on every backend). Both queue behind a held
/// transaction and the fair pool serves waiters in order: `operation` reads, `write`
/// commits, and only then does `operation` get the connection back. `write` runs in one
/// transaction: between separate statements it would give the connection back to `operation`.
async fn run_with_write_after_first_query<T>(
    state: &PrimaryAppState,
    operation: impl Future<Output = T>,
    write: impl AsyncFnOnce(&DatabaseTransaction),
) -> T {
    let blocker = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    let write = async {
        let txn = aster_forge_db::transaction::begin(state.writer_db())
            .await
            .unwrap();
        write(&txn).await;
        aster_forge_db::transaction::commit(txn).await.unwrap();
    };
    let (result, (), ()) = tokio::join!(operation, write, async {
        aster_forge_db::transaction::commit(blocker).await.unwrap();
    });
    result
}

async fn waiting_requests(state: &PrimaryAppState) -> u64 {
    auth_mail_request::Entity::find()
        .count(state.writer_db())
        .await
        .unwrap()
}

async fn issued_links(state: &PrimaryAppState) -> usize {
    common::stored_verification_links(state).await.len()
}

async fn queued_mail(state: &PrimaryAppState) -> u64 {
    state.forge_stores.mail_outbox.count_active().await.unwrap()
}

/// Known, eligible, unverified, disabled and unknown addresses take the same request path: one
/// request row each, and no link, cooldown or mail until the worker runs.
#[actix_web::test]
async fn the_request_path_records_one_row_and_nothing_else_for_every_address() {
    let state = fixture().await;
    update(state.writer_db(), "bobby", |active| {
        active.status = Set(UserStatus::Disabled);
    })
    .await;

    let mut expected = 0;
    for address in [
        "alice@example.com",
        "ALICE@Example.com",
        "bob@example.com",
        "nobody@example.com",
    ] {
        local::request_password_reset(&state, address, &NO_REQUEST_INFO)
            .await
            .expect("every valid address gets the same answer");
        expected += 1;
        assert_eq!(waiting_requests(&state).await, expected, "{address}");
    }
    for identifier in ["alice", "bobby", "nobody", "nobody@example.com"] {
        local::resend_register_activation(&state, identifier, &NO_REQUEST_INFO)
            .await
            .expect("every identifier gets the same answer");
        expected += 1;
        assert_eq!(waiting_requests(&state).await, expected, "{identifier}");
    }
    assert_eq!(issued_links(&state).await, 0);
    assert_eq!(queued_mail(&state).await, 0);

    // The worker takes every request once; only the eligible ones become mail.
    local::process_auth_mail_requests(&state).await.unwrap();
    assert_eq!(waiting_requests(&state).await, 0);
    // alice's reset (her two spellings share one cooldown); nothing for the verified, the
    // disabled or the unknown accounts' activation resends.
    assert_eq!(queued_mail(&state).await, 1);
}

/// The address changes owner between the request and the worker: the reset goes to the account
/// that owns the address when the worker runs, never to one that gave it up.
#[actix_web::test]
async fn a_password_reset_follows_the_address_owner_when_the_worker_runs() {
    let state = fixture().await;
    local::request_password_reset(&state, "alice@example.com", &NO_REQUEST_INFO)
        .await
        .unwrap();

    run_with_write_after_first_query(
        &state,
        local::process_auth_mail_requests(&state),
        async |txn| {
            update(txn, "alice", |active| {
                active.email = Set("alice-moved@example.com".to_string());
            })
            .await;
            update(txn, "bobby", |active| {
                active.email = Set("alice@example.com".to_string());
            })
            .await;
        },
    )
    .await
    .unwrap();

    common::flush_mail_outbox(&state).await;
    let sender = aster_forge_mail::memory_sender_ref(&state.mail_sender).unwrap();
    let message = sender.last_message().expect("the owner is mailed");
    assert_eq!(message.to.address, "alice@example.com");
    let token = common::extract_token_from_mail_message(&message, "/reset-password?token=")
        .expect("the reset mail carries a link");
    let reset = local::confirm_password_reset(&state, &token, "new-password-123")
        .await
        .unwrap();
    assert_eq!(reset.username, "bobby");
}

/// An account deleted between the request and the worker gets nothing.
#[actix_web::test]
async fn a_password_reset_for_an_account_deleted_before_the_worker_sends_nothing() {
    let state = fixture().await;
    let alice = find(state.writer_db(), "alice").await;
    local::request_password_reset(&state, "alice@example.com", &NO_REQUEST_INFO)
        .await
        .unwrap();

    run_with_write_after_first_query(
        &state,
        local::process_auth_mail_requests(&state),
        async |txn| {
            user::Entity::delete_by_id(alice.id)
                .exec(txn)
                .await
                .unwrap();
        },
    )
    .await
    .unwrap();

    assert_eq!(waiting_requests(&state).await, 0);
    assert_eq!(issued_links(&state).await, 0);
    assert_eq!(queued_mail(&state).await, 0);
}

/// A newer email change replaces the pending address before the worker runs: the older request
/// is superseded and mails nothing to the replaced address.
#[actix_web::test]
async fn a_superseded_email_change_request_mails_nothing() {
    let state = fixture().await;
    let alice = find(state.writer_db(), "alice").await;
    local::request_email_change(&state, alice.id, "alice-next@example.com")
        .await
        .unwrap();

    run_with_write_after_first_query(
        &state,
        local::process_auth_mail_requests(&state),
        async |txn| {
            update(txn, "alice", |active| {
                active.pending_email = Set(Some("alice-other@example.com".to_string()));
            })
            .await;
        },
    )
    .await
    .unwrap();

    assert_eq!(issued_links(&state).await, 0);
    assert_eq!(queued_mail(&state).await, 0);
}

/// The account is activated or disabled between the resend request and the worker; the locked
/// row decides and nothing is sent.
#[actix_web::test]
async fn an_activation_resend_rechecks_the_account_on_the_locked_row() {
    let state = fixture().await;
    for (status, verified) in [(UserStatus::Active, true), (UserStatus::Disabled, false)] {
        update(state.writer_db(), "alice", |active| {
            active.status = Set(UserStatus::Active);
            active.email_verified_at = Set(None);
        })
        .await;
        local::resend_register_activation(&state, "alice", &NO_REQUEST_INFO)
            .await
            .unwrap();

        run_with_write_after_first_query(
            &state,
            local::process_auth_mail_requests(&state),
            async |txn| {
                update(txn, "alice", |active| {
                    active.status = Set(status);
                    active.email_verified_at = Set(verified.then(chrono::Utc::now));
                })
                .await;
            },
        )
        .await
        .unwrap();

        assert_eq!(issued_links(&state).await, 0, "{status:?}");
        assert_eq!(queued_mail(&state).await, 0, "{status:?}");
    }
}

/// An unverified account's resend is sent once per cooldown, however often it is requested.
#[actix_web::test]
async fn activation_resends_within_the_cooldown_send_one_mail() {
    let state = fixture().await;
    update(state.writer_db(), "alice", |active| {
        active.email_verified_at = Set(None);
    })
    .await;
    for identifier in ["alice", "alice@example.com", "alice"] {
        local::resend_register_activation(&state, identifier, &NO_REQUEST_INFO)
            .await
            .unwrap();
    }

    local::process_auth_mail_requests(&state).await.unwrap();

    assert_eq!(issued_links(&state).await, 1);
    assert_eq!(queued_mail(&state).await, 1);
}

/// The account's address changes after the worker found the account by it and before the
/// worker locks the row: the locked row decides, and nothing is mailed to an address the
/// account no longer owns. The pause point holds the worker exactly in that window while the
/// change commits on another connection.
#[actix_web::test]
async fn a_password_reset_rechecks_the_address_on_the_locked_row() {
    use aster_forge_db::interleave::Scenario;

    let state = fixture_with_pool_size(2).await;
    // SQLite has one writer: the worker's transaction already wrote (it deleted the request), so
    // the concurrent change could only commit after the worker. The one-connection tests above
    // cover SQLite's serialized order.
    if state.writer_db().get_database_backend() == sea_orm::DbBackend::Sqlite {
        return;
    }
    local::request_password_reset(&state, "alice@example.com", &NO_REQUEST_INFO)
        .await
        .unwrap();
    let scenario = Scenario::new();
    let found = scenario
        .arm("auth_mail.password_reset.found")
        .expect("the point arms");
    let worker_state = state.clone();
    let worker = scenario.spawn_local("worker", async move {
        local::process_auth_mail_requests(&worker_state).await
    });

    let paused = found.reached().await.expect("the worker found alice");
    update(state.writer_db(), "alice", |active| {
        active.email = Set("alice-moved@example.com".to_string());
    })
    .await;
    paused.release();
    worker
        .join()
        .await
        .expect("the worker finishes")
        .expect("processing succeeds");

    assert_eq!(waiting_requests(&state).await, 0);
    assert_eq!(issued_links(&state).await, 0);
    assert_eq!(queued_mail(&state).await, 0);
}

/// `alice` with a requested and mailed change to `alice-next@example.com`, her one-second send
/// cooldown over.
async fn pending_change_fixture() -> (PrimaryAppState, user::Model, String) {
    let state = fixture().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::definitions::AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS_KEY,
        "1",
    ));
    let alice = find(state.writer_db(), "alice").await;
    let link = request_and_mail_change(&state, alice.id, "alice-next@example.com").await;
    (state, alice, link)
}

/// Requests a change to `address`, mails its link and waits for the cooldown to end.
async fn request_and_mail_change(state: &PrimaryAppState, user_id: i64, address: &str) -> String {
    local::request_email_change(state, user_id, address)
        .await
        .unwrap();
    common::flush_mail_outbox(state).await;
    let link = common::extract_verification_token_from_mail_sender(&state.mail_sender)
        .expect("the confirmation link is mailed");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    link
}

/// Runs `meanwhile` after a resend read the pending address and before it locks the account row
/// (the resend holds no connection there, so this works on every backend), and checks that the
/// resend then answers like one that sent nothing.
async fn resend_does_nothing_after<T>(
    state: &PrimaryAppState,
    user_id: i64,
    meanwhile: impl Future<Output = T>,
) -> T {
    let scenario = aster_forge_db::interleave::Scenario::new();
    let found = scenario
        .arm("email_change.resend.found")
        .expect("the point arms");
    let resend_state = state.clone();
    let resend = scenario.spawn_local("resend", async move {
        local::resend_email_change(&resend_state, user_id).await
    });

    let paused = found
        .reached()
        .await
        .expect("the resend read the pending address");
    let output = meanwhile.await;
    paused.release();
    let resent = resend
        .join()
        .await
        .expect("the resend finishes")
        .expect("a superseded resend is not an error");

    assert_eq!(resent, None);
    assert_eq!(waiting_requests(state).await, 0);
    output
}

/// The change is confirmed while it is being resent: the resend changes nothing.
#[actix_web::test]
async fn a_resend_of_a_change_confirmed_meanwhile_does_nothing() {
    let (state, alice, link) = pending_change_fixture().await;

    resend_does_nothing_after(&state, alice.id, async {
        local::confirm_contact_verification(&state, &link)
            .await
            .unwrap();
    })
    .await;

    let alice = find(state.writer_db(), "alice").await;
    assert_eq!(alice.email, "alice-next@example.com");
    assert_eq!(alice.pending_email, None);
}

/// A newer change is requested while the older one is being resent: the newer one keeps its
/// address and its link. Its cooldown is over, so only the recheck stops the resend.
#[actix_web::test]
async fn a_resend_keeps_a_newer_change_requested_meanwhile() {
    let (state, alice, _) = pending_change_fixture().await;

    let newer_link = resend_does_nothing_after(
        &state,
        alice.id,
        request_and_mail_change(&state, alice.id, "alice-other@example.com"),
    )
    .await;

    let pending = find(state.writer_db(), "alice").await.pending_email;
    assert_eq!(pending.as_deref(), Some("alice-other@example.com"));
    local::confirm_contact_verification(&state, &newer_link)
        .await
        .expect("the newer link still works");
    let alice = find(state.writer_db(), "alice").await;
    assert_eq!(alice.email, "alice-other@example.com");
}
