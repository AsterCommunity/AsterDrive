//! Authentication one-time state never depends on cache availability or fallback copies.
use crate::common;
use aster_drive::db::repository::auth_once_state_repo::{consume, reserve};
use aster_drive_model::entities::auth_once_state;
use aster_forge_db::ExecuteSql as _;
use aster_forge_db::clock::WaitBound;
use chrono::Duration;
use sea_orm::{EntityTrait, PaginatorTrait, QueryOrder};

#[tokio::test]
async fn auth_once_state_concurrent_consumers_and_reservations_have_one_winner() {
    let state = common::setup_with_pool_size(4).await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(10);
    let outcomes = futures::future::join_all((0..12).map(|_| {
        reserve(
            state.writer_db(),
            "passkey:registration:123",
            "registration",
            expiry,
            now,
        )
    }))
    .await;
    assert_eq!(
        outcomes
            .into_iter()
            .filter(|value| matches!(value, Ok(true)))
            .count(),
        1
    );
    assert!(
        reserve(
            state.writer_db(),
            "passkey:login:123",
            "challenge",
            expiry,
            now
        )
        .await
        .unwrap()
    );
    let outcomes = futures::future::join_all(
        (0..12).map(|_| consume(state.writer_db(), "passkey:login:123", now)),
    )
    .await;
    assert_eq!(
        outcomes
            .into_iter()
            .filter(|value| matches!(value, Ok(Some(payload)) if payload == "challenge"))
            .count(),
        1
    );
    assert!(
        !reserve(
            state.writer_db(),
            "passkey:registration:123",
            "registration",
            expiry,
            now
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn auth_once_state_expiry_collection_is_indexed_and_bounded() {
    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expired = now - Duration::minutes(1);
    for i in 0..300 {
        // Insert fixtures directly: production reservation also collects expired rows.
        auth_once_state::Entity::insert(auth_once_state::ActiveModel {
            key_hash: sea_orm::Set(format!("{i:064x}")),
            payload: sea_orm::Set("expired".into()),
            expires_at: sea_orm::Set(expired),
        })
        .exec(state.writer_db())
        .await
        .unwrap();
    }
    reserve(
        state.writer_db(),
        "fresh",
        "value",
        now + Duration::minutes(5),
        now,
    )
    .await
    .unwrap();
    assert_eq!(
        auth_once_state::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        173
    );
    assert_eq!(
        consume(state.writer_db(), "fresh", now)
            .await
            .unwrap()
            .as_deref(),
        Some("value")
    );
    assert!(
        consume(state.writer_db(), "missing", now)
            .await
            .unwrap()
            .is_none()
    );
    let row = auth_once_state::Entity::find()
        .order_by_asc(auth_once_state::Column::ExpiresAt)
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert!(row.expires_at < now);
}

#[tokio::test]
async fn auth_once_state_backend_errors_cannot_authorize_or_consume_again() {
    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(5);
    assert!(
        reserve(state.writer_db(), "challenge", "payload", expiry, now)
            .await
            .unwrap()
    );
    state
        .writer_db()
        .execute_sql("DROP TABLE auth_once_states")
        .await
        .unwrap();
    assert!(consume(state.writer_db(), "challenge", now).await.is_err());
    assert!(
        reserve(
            state.writer_db(),
            "challenge-after-drop",
            "payload",
            expiry,
            now
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn auth_once_state_payload_budget_preserves_large_valid_challenges() {
    let state = common::setup().await;
    let now = state.clock().now_unlocked(WaitBound::NoLock).unwrap();
    let expiry = now + Duration::minutes(5);
    let payload = "x".repeat(256 * 1024);
    assert!(
        reserve(state.writer_db(), "large", &payload, expiry, now)
            .await
            .unwrap()
    );
    assert_eq!(
        consume(state.writer_db(), "large", now)
            .await
            .unwrap()
            .as_deref(),
        Some(payload.as_str())
    );
    assert!(
        reserve(
            state.writer_db(),
            "oversized",
            &(payload + "x"),
            expiry,
            now
        )
        .await
        .is_err()
    );
}
