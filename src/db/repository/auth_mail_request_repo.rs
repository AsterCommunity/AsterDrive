//! Repository of the deferred account-mail requests (`auth_mail_requests`).

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::auth_mail_request::{self, Entity as AuthMailRequest};

/// Records one request.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: auth_mail_request::ActiveModel,
) -> Result<()> {
    model.insert(db).await.map(|_| ()).map_err(AsterError::from)
}

/// How many requests wait for the worker.
pub async fn count<C: ConnectionTrait>(db: &C) -> Result<u64> {
    AuthMailRequest::find()
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// The oldest waiting requests, at most `limit`.
pub async fn oldest<C: ConnectionTrait>(
    db: &C,
    limit: u64,
) -> Result<Vec<auth_mail_request::Model>> {
    AuthMailRequest::find()
        .order_by_asc(auth_mail_request::Column::Id)
        .limit(limit)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Removes a request; whether this call removed it (a concurrent worker may have taken it).
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    AuthMailRequest::delete_many()
        .filter(auth_mail_request::Column::Id.eq(id))
        .exec(db)
        .await
        .map(|result| result.rows_affected == 1)
        .map_err(AsterError::from)
}
