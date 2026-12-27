//! Remote-node request nonces are reserved once in their own table with expiry cleanup.
use crate::common;
use aster_drive::db::repository::remote_request_nonce_repo::reserve;
use aster_drive_model::entities::{auth_once_state, remote_request_nonce};
use chrono::{Duration, Utc};
use sea_orm::{EntityTrait, PaginatorTrait, QueryOrder};

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn remote_request_nonce_reservations_have_one_winner() {
    let state = common::setup_with_pool_size(4).await;
    let expiry = Utc::now() + Duration::minutes(10);
    let key = "internal_remote_nonce:access-key:nonce-123";
    let outcomes =
        futures::future::join_all((0..12).map(|_| reserve(state.writer_db(), key, expiry))).await;
    assert_eq!(
        outcomes
            .into_iter()
            .filter(|value| matches!(value, Ok(true)))
            .count(),
        1
    );
    assert!(!reserve(state.writer_db(), key, expiry).await.unwrap());
    assert!(
        reserve(
            state.writer_db(),
            "internal_remote_nonce:access-key:other",
            expiry
        )
        .await
        .unwrap()
    );
    assert!(
        reserve(state.writer_db(), &"k".repeat(1025), expiry)
            .await
            .is_err(),
        "keys over the documented budget are refused before any write"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn remote_request_nonce_expiry_collection_is_indexed_and_bounded() {
    let state = common::setup().await;
    let expired = Utc::now() - Duration::minutes(1);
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
    reserve(
        state.writer_db(),
        "fresh",
        Utc::now() + Duration::minutes(5),
    )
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
    assert!(row.expires_at < Utc::now());
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk test cleanup (`sea_orm::EntityTrait::delete_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn clearing_passkey_rows_does_not_affect_remote_request_nonces() {
    use aster_drive::db::repository::auth_once_state_repo;

    let state = common::setup().await;
    let expiry = Utc::now() + Duration::minutes(5);
    let nonce_key = "internal_remote_nonce:access-key:shared-key";
    assert!(reserve(state.writer_db(), nonce_key, expiry).await.unwrap());
    assert!(
        auth_once_state_repo::reserve(state.writer_db(), nonce_key, "challenge", expiry)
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
    assert!(!reserve(state.writer_db(), nonce_key, expiry).await.unwrap());
    assert_eq!(
        remote_request_nonce::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn remote_request_nonce_backend_errors_fail_closed() {
    let state = common::setup().await;
    let expiry = Utc::now() + Duration::minutes(5);
    assert!(
        reserve(state.writer_db(), "challenge", expiry)
            .await
            .unwrap()
    );
    use sea_orm::ConnectionTrait;
    state
        .writer_db()
        .execute_unprepared("DROP TABLE remote_request_nonces")
        .await
        .unwrap();
    assert!(
        reserve(state.writer_db(), "challenge", expiry)
            .await
            .is_err()
    );
}
