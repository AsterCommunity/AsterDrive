//! 仓储模块：`user_invitation_repo`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::user_invitation::{self, Entity as UserInvitation};
use aster_drive_model::types::UserInvitationStatus;

/// Inserts a new user invitation from the given active model.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: user_invitation::ActiveModel,
) -> Result<user_invitation::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Loads an invitation by id, returning `record_not_found` when absent.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<user_invitation::Model> {
    UserInvitation::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found("user invitation not found"))
}

/// Resolves an invitation by the hash of its redemption token, regardless of
/// status. Returns `None` when no invitation carries the hash.
pub async fn find_by_token_hash<C: ConnectionTrait>(
    db: &C,
    token_hash: &str,
) -> Result<Option<user_invitation::Model>> {
    UserInvitation::find()
        .filter(user_invitation::Column::TokenHash.eq(token_hash))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the still-pending invitations sent to one email, newest first; used
/// for rate limiting and duplicate-invite checks.
pub async fn find_pending_by_email<C: ConnectionTrait>(
    db: &C,
    email: &str,
) -> Result<Vec<user_invitation::Model>> {
    UserInvitation::find()
        .filter(user_invitation::Column::Email.eq(email))
        .filter(user_invitation::Column::Status.eq(UserInvitationStatus::Pending))
        .order_by_desc(user_invitation::Column::CreatedAt)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of all invitations newest-first, together with the
/// total invitation count.
pub async fn list_cursor(
    db: &DatabaseConnection,
    limit: aster_forge_api::PageLimit,
    after: Option<(chrono::DateTime<Utc>, i64)>,
) -> Result<aster_forge_api::CursorPage<user_invitation::Model, aster_forge_api::DateTimeIdCursor>> {
    let base_query = UserInvitation::find();
    let total = base_query.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(aster_forge_api::CursorPage::new(
            Vec::new(),
            0,
            limit.get(),
            None,
        ));
    }
    let mut query = base_query
        .order_by_desc(user_invitation::Column::CreatedAt)
        .order_by_desc(user_invitation::Column::Id);
    if let Some((created_at, id)) = after {
        query = query.filter(sea_orm::Condition::any().add(
            user_invitation::Column::CreatedAt.lt(created_at),
        ).add(
            sea_orm::Condition::all()
                .add(user_invitation::Column::CreatedAt.eq(created_at))
                .add(user_invitation::Column::Id.lt(id)),
        ));
    }
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(aster_forge_api::CursorPage::from_overfetch(
        items,
        total,
        limit,
        |last| aster_forge_api::DateTimeIdCursor {
            value: last.created_at,
            id: last.id,
        },
    ))
}

/// Counts every invitation regardless of status.
pub async fn count_all(db: &DatabaseConnection) -> Result<u64> {
    UserInvitation::find()
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Conditionally revokes an invitation. Returns `false` when the invitation is
/// absent or no longer pending; a pending invitation is transitioned to
/// `Revoked` with the revocation time recorded.
pub async fn mark_revoked_if_pending<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    let now = Utc::now();
    let result = UserInvitation::update_many()
        .col_expr(
            user_invitation::Column::Status,
            Expr::value(UserInvitationStatus::Revoked),
        )
        .col_expr(user_invitation::Column::UpdatedAt, Expr::value(now))
        .col_expr(user_invitation::Column::RevokedAt, Expr::value(Some(now)))
        .filter(user_invitation::Column::Id.eq(id))
        .filter(user_invitation::Column::Status.eq(UserInvitationStatus::Pending))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Conditionally marks an invitation expired. Returns `false` when the
/// invitation is absent or no longer pending.
pub async fn mark_expired_if_pending<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    let result = UserInvitation::update_many()
        .col_expr(
            user_invitation::Column::Status,
            Expr::value(UserInvitationStatus::Expired),
        )
        .col_expr(user_invitation::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(user_invitation::Column::Id.eq(id))
        .filter(user_invitation::Column::Status.eq(UserInvitationStatus::Pending))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Conditionally accepts a pending, still-valid invitation on behalf of the
/// user who redeemed it. Returns `false` when the invitation is absent, no
/// longer pending, or already past its expiry.
pub async fn mark_accepted_if_pending<C: ConnectionTrait>(
    db: &C,
    id: i64,
    accepted_user_id: i64,
) -> Result<bool> {
    let now = Utc::now();
    let result = UserInvitation::update_many()
        .col_expr(
            user_invitation::Column::Status,
            Expr::value(UserInvitationStatus::Accepted),
        )
        .col_expr(
            user_invitation::Column::AcceptedUserId,
            Expr::value(Some(accepted_user_id)),
        )
        .col_expr(user_invitation::Column::AcceptedAt, Expr::value(Some(now)))
        .col_expr(user_invitation::Column::UpdatedAt, Expr::value(now))
        .filter(user_invitation::Column::Id.eq(id))
        .filter(user_invitation::Column::Status.eq(UserInvitationStatus::Pending))
        .filter(user_invitation::Column::ExpiresAt.gt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Persists a full invitation model (all fields written back), e.g. after the
/// caller mutated it directly.
pub async fn save<C: ConnectionTrait>(
    db: &C,
    invitation: user_invitation::Model,
) -> Result<user_invitation::Model> {
    invitation
        .into_active_model()
        .update(db)
        .await
        .map_err(AsterError::from)
}
