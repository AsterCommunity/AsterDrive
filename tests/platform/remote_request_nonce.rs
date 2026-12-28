//! Remote-node request nonces are reserved once in their own table with expiry cleanup.
use crate::common;
use aster_drive::db::repository::remote_request_nonce_repo::reserve;
use aster_drive_model::entities::{auth_once_state, remote_request_nonce};
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::WaitBound;
use chrono::Duration;
use sea_orm::{EntityTrait, PaginatorTrait, QueryOrder};

#[tokio::test]
async fn remote_request_nonce_reservations_have_one_winner() {
    let state = common::setup_with_pool_size(4).await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(10);
    let key = "internal_remote_nonce:access-key:nonce-123";
    let outcomes =
        futures::future::join_all((0..12).map(|_| reserve(state.writer_db(), key, expiry, now)))
            .await;
    assert_eq!(
        outcomes
            .into_iter()
            .filter(|value| matches!(value, Ok(true)))
            .count(),
        1
    );
    assert!(!reserve(state.writer_db(), key, expiry, now).await.unwrap());
    assert!(
        reserve(
            state.writer_db(),
            "internal_remote_nonce:access-key:other",
            expiry,
            now
        )
        .await
        .unwrap()
    );
    assert!(
        reserve(state.writer_db(), &"k".repeat(1025), expiry, now)
            .await
            .is_err(),
        "keys over the documented budget are refused before any write"
    );
}

#[tokio::test]
async fn remote_request_nonce_expiry_collection_is_indexed_and_bounded() {
    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expired = now - Duration::minutes(1);
    for i in 0..300 {
        // Insert fixtures directly: production reservation also collects expired rows.
        remote_request_nonce::Entity::insert(remote_request_nonce::ActiveModel {
            key_hash: sea_orm::Set(format!("{i:064x}")),
            expires_at: sea_orm::Set(expired),
        })
        .exec(state.writer_db())
        .await
        .unwrap();
    }
    reserve(state.writer_db(), "fresh", now + Duration::minutes(5), now)
        .await
        .unwrap();
    assert_eq!(
        remote_request_nonce::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        173
    );
    let row = remote_request_nonce::Entity::find()
        .order_by_asc(remote_request_nonce::Column::ExpiresAt)
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert!(row.expires_at < now);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test clears fixture passkey ceremony rows with one bulk delete"
)]
async fn clearing_passkey_rows_does_not_affect_remote_request_nonces() {
    use aster_drive::db::repository::auth_once_state_repo;

    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(5);
    let nonce_key = "internal_remote_nonce:access-key:shared-key";
    assert!(
        reserve(state.writer_db(), nonce_key, expiry, now)
            .await
            .unwrap()
    );
    assert!(
        auth_once_state_repo::reserve(state.writer_db(), nonce_key, "challenge", expiry, now)
            .await
            .unwrap()
    );

    // Clearing the passkey ceremony rows neither releases the remote nonce reservation nor
    // turns the passkey row into a remote nonce.
    auth_once_state::Entity::delete_many()
        .exec(state.writer_db())
        .await
        .unwrap();
    assert_eq!(
        auth_once_state::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        0
    );
    assert!(
        !reserve(state.writer_db(), nonce_key, expiry, now)
            .await
            .unwrap()
    );
    assert_eq!(
        remote_request_nonce::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn remote_request_nonce_backend_errors_fail_closed() {
    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(5);
    assert!(
        reserve(state.writer_db(), "challenge", expiry, now)
            .await
            .unwrap()
    );
    state
        .writer_db()
        .execute_sql("DROP TABLE remote_request_nonces")
        .await
        .unwrap();
    assert!(
        reserve(state.writer_db(), "challenge", expiry, now)
            .await
            .is_err()
    );
}
