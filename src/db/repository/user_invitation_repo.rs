//! 仓储模块：`user_invitation_repo`。

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::db::repository::cursor::{after_value, decode_cursor_value, encode_cursor_value};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::user_invitation::{self, Entity as UserInvitation};
use aster_drive_model::types::UserInvitationStatus;
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};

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

/// Returns one cursor page of all invitations newest-first, ordered by
/// `(created_at, id)` descending.
pub async fn find_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
) -> Result<CursorPage<user_invitation::Model, StringIdCursor>> {
    let base = UserInvitation::find();
    let total = base.clone().count(db).await.map_err(AsterError::from)?;

    let mut query = base;
    if let Some((value, id)) = after {
        let created_at = decode_cursor_value::<DateTime<Utc>>(&value, "user invitation")?;
        query = query.filter(after_value(
            user_invitation::Column::CreatedAt,
            user_invitation::Column::Id,
            created_at,
            id,
            SortOrder::Desc,
        ));
    }

    let items = query
        .order_by_desc(user_invitation::Column::CreatedAt)
        .order_by_desc(user_invitation::Column::Id)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |invitation| StringIdCursor {
            value: encode_cursor_value(&invitation.created_at),
            id: invitation.id,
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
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
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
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
