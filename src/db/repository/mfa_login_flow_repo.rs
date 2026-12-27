//! 仓储模块：`mfa_login_flow_repo`。

use aster_forge_db::lock::{Locked, touch_one_for_update};
use aster_forge_db::transaction::InTransaction;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    ExprTrait, QueryFilter, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::mfa_login_flow::{self, Entity as MfaLoginFlow};

/// Inserts a new MFA login flow from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: mfa_login_flow::ActiveModel,
) -> Result<mfa_login_flow::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Resolves a login flow by its flow-token hash, without lifecycle filtering;
/// callers must still check consumption and expiry.
pub async fn find_by_flow_token_hash<C: ConnectionTrait>(
    db: &C,
    flow_token_hash: &str,
) -> Result<Option<mfa_login_flow::Model>> {
    MfaLoginFlow::find()
        .filter(mfa_login_flow::Column::FlowTokenHash.eq(flow_token_hash))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Acquire the flow's verification guard before reading its attempt budget. Must be called in
/// a writer transaction and held through factor consumption, session insertion and commit.
/// SQLite has no SELECT FOR UPDATE: an initial no-op UPDATE acquires its writer reservation
/// before any transactional snapshot read, avoiding a deferred read-to-write upgrade race.
pub async fn lock_for_verification<C: InTransaction>(
    db: &C,
    flow_token_hash: &str,
) -> Result<Option<mfa_login_flow::Model>> {
    let filter = Condition::all().add(mfa_login_flow::Column::FlowTokenHash.eq(flow_token_hash));
    Ok(
        touch_one_for_update::<MfaLoginFlow>(db, filter, mfa_login_flow::Column::AttemptCount)
            .await
            .map_err(AsterError::from)?
            .into_option()
            .map(Locked::into_row),
    )
}

/// Increments a flow's attempt count only from the expected value, below the
/// max, within expiry and while unconsumed — a CAS against concurrent
/// verifications. When `consume_at` is set the flow is marked consumed in the
/// same statement. Returns `false` when any guard fails, leaving the row
/// untouched.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn increment_attempts<C: ConnectionTrait>(
    db: &C,
    id: i64,
    expected_attempts: i32,
    max_attempts: i32,
    now: chrono::DateTime<Utc>,
    consume_at: Option<chrono::DateTime<Utc>>,
) -> Result<bool> {
    let mut update = MfaLoginFlow::update_many()
        .col_expr(
            mfa_login_flow::Column::AttemptCount,
            Expr::col(mfa_login_flow::Column::AttemptCount).add(1),
        )
        .filter(mfa_login_flow::Column::Id.eq(id))
        .filter(mfa_login_flow::Column::AttemptCount.eq(expected_attempts))
        .filter(mfa_login_flow::Column::AttemptCount.lt(max_attempts))
        .filter(mfa_login_flow::Column::ExpiresAt.gt(now))
        .filter(mfa_login_flow::Column::ConsumedAt.is_null());
    if let Some(consume_at) = consume_at {
        update = update.col_expr(
            mfa_login_flow::Column::ConsumedAt,
            Expr::value(Some(consume_at)),
        );
    }
    let result = update.exec(db).await.map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Marks a flow consumed on successful verification, guarded by the expected
/// attempt count, the attempt budget, expiry and non-consumption. Returns
/// `false` when any guard fails, so a flow cannot be consumed twice.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn consume<C: ConnectionTrait>(
    db: &C,
    id: i64,
    expected_attempts: i32,
    max_attempts: i32,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    let result = MfaLoginFlow::update_many()
        .col_expr(mfa_login_flow::Column::ConsumedAt, Expr::value(Some(now)))
        .filter(mfa_login_flow::Column::Id.eq(id))
        .filter(mfa_login_flow::Column::AttemptCount.eq(expected_attempts))
        .filter(mfa_login_flow::Column::AttemptCount.lt(max_attempts))
        .filter(mfa_login_flow::Column::ExpiresAt.gt(now))
        .filter(mfa_login_flow::Column::ConsumedAt.is_null())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Removes every login flow of a user, returning the number of deleted rows.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_for_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let result = MfaLoginFlow::delete_many()
        .filter(mfa_login_flow::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Removes flows that expired before `now`, returning the number of deleted rows.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn cleanup_expired(db: &DatabaseConnection, now: chrono::DateTime<Utc>) -> Result<u64> {
    let result = MfaLoginFlow::delete_many()
        .filter(mfa_login_flow::Column::ExpiresAt.lt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}
