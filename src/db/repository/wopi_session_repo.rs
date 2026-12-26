//! 仓储模块：`wopi_session_repo`。

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::wopi_session::{self, Entity as WopiSession};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

/// Publication reads are current reads, synchronized with session deletion/expiry updates.
pub(crate) async fn find_for_authorization<C: InTransaction>(
    db: &C,
    id: i64,
    for_update: bool,
) -> Result<Option<wopi_session::Model>> {
    if for_update {
        return Ok(WopiSession::find_by_id(id)
            .one_for_update(db)
            .await
            .map_err(AsterError::from)?
            .into_option()
            .map(Locked::into_row));
    }
    WopiSession::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Inserts a new WOPI session from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: wopi_session::ActiveModel,
) -> Result<wopi_session::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Resolves a WOPI session by the hash of its access token, regardless of
/// expiry. Returns `None` when no session carries the hash.
pub async fn find_by_token_hash(
    db: &DatabaseConnection,
    token_hash: &str,
) -> Result<Option<wopi_session::Model>> {
    WopiSession::find()
        .filter(wopi_session::Column::TokenHash.eq(token_hash))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Deletes a WOPI session by id; succeeds even when the id is absent.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<()> {
    WopiSession::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Removes sessions whose expiry has passed, returning the number of deleted rows.
pub async fn delete_expired(db: &DatabaseConnection) -> Result<u64> {
    let result = WopiSession::delete_many()
        .filter(wopi_session::Column::ExpiresAt.lt(Utc::now()))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}
