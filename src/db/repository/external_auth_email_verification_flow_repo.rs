//! 仓储模块：`external_auth_email_verification_flow_repo`。

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::external_auth_email_verification_flow::{
    self, Entity as ExternalAuthEmailVerificationFlow,
};

/// Inserts a new email verification flow from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: external_auth_email_verification_flow::ActiveModel,
) -> Result<external_auth_email_verification_flow::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Resolves a flow by its flow-token hash, but only while it is unconsumed and
/// unexpired at `now`. Returns `None` for unknown, consumed or expired flows.
pub async fn find_active_by_flow_token_hash(
    db: &DatabaseConnection,
    flow_token_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<Option<external_auth_email_verification_flow::Model>> {
    ExternalAuthEmailVerificationFlow::find()
        .filter(external_auth_email_verification_flow::Column::FlowTokenHash.eq(flow_token_hash))
        .filter(external_auth_email_verification_flow::Column::ConsumedAt.is_null())
        .filter(external_auth_email_verification_flow::Column::ExpiresAt.gt(now))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Resolves a flow by the hash of the verification token emailed to the user,
/// only while it is unconsumed and unexpired at `now`.
pub async fn find_active_by_verification_token_hash(
    db: &DatabaseConnection,
    verification_token_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<Option<external_auth_email_verification_flow::Model>> {
    ExternalAuthEmailVerificationFlow::find()
        .filter(
            external_auth_email_verification_flow::Column::VerificationTokenHash
                .eq(verification_token_hash),
        )
        .filter(external_auth_email_verification_flow::Column::ConsumedAt.is_null())
        .filter(external_auth_email_verification_flow::Column::ExpiresAt.gt(now))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Records the requested target email and verification token hash on a flow
/// that has not issued an email yet (verification token still NULL), is
/// unconsumed and unexpired. Returns `false` when any guard fails, so a flow
/// cannot be re-targeted once an email was sent.
pub async fn update_email_request<C: ConnectionTrait>(
    db: &C,
    flow: external_auth_email_verification_flow::Model,
    target_email: &str,
    verification_token_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    let result = ExternalAuthEmailVerificationFlow::update_many()
        .col_expr(
            external_auth_email_verification_flow::Column::TargetEmail,
            Expr::value(Some(target_email.to_string())),
        )
        .col_expr(
            external_auth_email_verification_flow::Column::VerificationTokenHash,
            Expr::value(Some(verification_token_hash.to_string())),
        )
        .col_expr(
            external_auth_email_verification_flow::Column::EmailRequestedAt,
            Expr::value(Some(now)),
        )
        .filter(external_auth_email_verification_flow::Column::Id.eq(flow.id))
        .filter(external_auth_email_verification_flow::Column::VerificationTokenHash.is_null())
        .filter(external_auth_email_verification_flow::Column::ConsumedAt.is_null())
        .filter(external_auth_email_verification_flow::Column::ExpiresAt.gt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// One-shot consumption: marks the flow consumed only while it is unused and
/// unexpired at execution time. Returns `false` when the flow is absent,
/// already consumed, or expired.
pub async fn mark_consumed_if_unused<C: ConnectionTrait>(
    db: &C,
    id: i64,
    now: DateTime<Utc>,
) -> Result<bool> {
    let execution_now = now;
    let result = ExternalAuthEmailVerificationFlow::update_many()
        .col_expr(
            external_auth_email_verification_flow::Column::ConsumedAt,
            Expr::value(Some(execution_now)),
        )
        .filter(external_auth_email_verification_flow::Column::Id.eq(id))
        .filter(external_auth_email_verification_flow::Column::ConsumedAt.is_null())
        .filter(external_auth_email_verification_flow::Column::ExpiresAt.gt(execution_now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Removes flows that expired before `now`, returning the number of deleted rows.
pub async fn cleanup_expired(db: &DatabaseConnection, now: chrono::DateTime<Utc>) -> Result<u64> {
    let result = ExternalAuthEmailVerificationFlow::delete_many()
        .filter(external_auth_email_verification_flow::Column::ExpiresAt.lt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Called inside the authenticated completion transaction. SQL locks lifecycle state before
/// deciding consumption; SQLite obtains writer admission before its first snapshot read.
pub async fn lock_by_id<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    id: i64,
) -> Result<Option<external_auth_email_verification_flow::Model>> {
    use aster_forge_db::lock::LockingSelect;
    use sea_orm::DbBackend;
    if db.get_database_backend() == DbBackend::Sqlite {
        ExternalAuthEmailVerificationFlow::update_many()
            .col_expr(
                external_auth_email_verification_flow::Column::Id,
                Expr::col(external_auth_email_verification_flow::Column::Id),
            )
            .filter(external_auth_email_verification_flow::Column::Id.eq(id))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
    }
    ExternalAuthEmailVerificationFlow::find_by_id(id)
        .one_for_update(db)
        .await
        .map(|locked| {
            locked
                .into_option()
                .map(aster_forge_db::lock::Locked::into_row)
        })
        .map_err(AsterError::from)
}
