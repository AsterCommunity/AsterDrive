//! 仓储模块：`mfa_totp_setup_flow_repo`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::mfa_totp_setup_flow::{self, Entity as MfaTotpSetupFlow};

/// Inserts a new TOTP setup flow from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: mfa_totp_setup_flow::ActiveModel,
) -> Result<mfa_totp_setup_flow::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Resolves a setup flow by its flow-token hash, but only while it is
/// unconsumed and unexpired at `now`. Returns `None` for unknown, consumed or
/// expired flows.
pub async fn find_active_by_flow_token_hash<C: ConnectionTrait>(
    db: &C,
    flow_token_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<Option<mfa_totp_setup_flow::Model>> {
    MfaTotpSetupFlow::find()
        .filter(mfa_totp_setup_flow::Column::FlowTokenHash.eq(flow_token_hash))
        .filter(mfa_totp_setup_flow::Column::ConsumedAt.is_null())
        .filter(mfa_totp_setup_flow::Column::ExpiresAt.gt(now))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Marks a setup flow consumed at `now`, only while unconsumed and unexpired.
/// Returns `false` when the flow is absent, already consumed, or expired, so
/// the final confirmation cannot run twice.
pub async fn consume<C: ConnectionTrait>(
    db: &C,
    id: i64,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    let result = MfaTotpSetupFlow::update_many()
        .col_expr(
            mfa_totp_setup_flow::Column::ConsumedAt,
            Expr::value(Some(now)),
        )
        .filter(mfa_totp_setup_flow::Column::Id.eq(id))
        .filter(mfa_totp_setup_flow::Column::ConsumedAt.is_null())
        .filter(mfa_totp_setup_flow::Column::ExpiresAt.gt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Removes every TOTP setup flow of a user, returning the number of deleted rows.
pub async fn delete_all_for_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let result = MfaTotpSetupFlow::delete_many()
        .filter(mfa_totp_setup_flow::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Removes setup flows that expired before `now`, returning the number of
/// deleted rows.
pub async fn cleanup_expired(db: &DatabaseConnection, now: chrono::DateTime<Utc>) -> Result<u64> {
    let result = MfaTotpSetupFlow::delete_many()
        .filter(mfa_totp_setup_flow::Column::ExpiresAt.lt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// One page of the flows still unconsumed and unexpired at `now`, in id order after
/// `after_id`, for the startup step that reseals legacy MFA envelopes.
// TODO(v1.0.0): remove legacy MFA envelope migration
pub async fn find_active_page_after<C: ConnectionTrait>(
    db: &C,
    after_id: i64,
    limit: u64,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<mfa_totp_setup_flow::Model>> {
    MfaTotpSetupFlow::find()
        .filter(mfa_totp_setup_flow::Column::Id.gt(after_id))
        .filter(mfa_totp_setup_flow::Column::ConsumedAt.is_null())
        .filter(mfa_totp_setup_flow::Column::ExpiresAt.gt(now))
        .order_by_asc(mfa_totp_setup_flow::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Replaces the secret envelope only while it is still `current`, so concurrent reseals (several
/// instances starting together) write one of them and never overwrite a newer secret. Returns
/// whether this call replaced it.
// TODO(v1.0.0): remove legacy MFA envelope migration
pub async fn replace_secret_ciphertext<C: ConnectionTrait>(
    db: &C,
    id: i64,
    current: &str,
    replacement: &str,
) -> Result<bool> {
    let result = MfaTotpSetupFlow::update_many()
        .col_expr(
            mfa_totp_setup_flow::Column::SecretCiphertext,
            Expr::value(replacement),
        )
        .filter(mfa_totp_setup_flow::Column::Id.eq(id))
        .filter(mfa_totp_setup_flow::Column::SecretCiphertext.eq(current))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}
