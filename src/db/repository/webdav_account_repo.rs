//! 仓储模块：`webdav_account_repo`。

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::webdav_account::{self, Entity as WebdavAccount};
use aster_forge_api::{CursorPage, IdCursor, PageLimit, SortOrder};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;

/// Loads a WebDAV account by id, returning `record_not_found` when absent.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<webdav_account::Model> {
    WebdavAccount::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("webdav_account #{id}")))
}

/// Current credential facts for request admission reads.
pub(crate) async fn find_for_authorization<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<Option<webdav_account::Model>> {
    WebdavAccount::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Current credential facts for transactional publication; locks the account row.
pub(crate) async fn lock_for_authorization<C: InTransaction>(
    db: &C,
    id: i64,
) -> Result<Option<webdav_account::Model>> {
    Ok(WebdavAccount::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Finds a WebDAV account by its login username. Returns `None` when no
/// account carries the username.
pub async fn find_by_username(
    db: &DatabaseConnection,
    username: &str,
) -> Result<Option<webdav_account::Model>> {
    WebdavAccount::find()
        .filter(webdav_account::Column::Username.eq(username))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the user's personal WebDAV accounts (team_id NULL), ordered by id.
pub async fn find_by_user(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<webdav_account::Model>> {
    WebdavAccount::find()
        .filter(webdav_account::Column::UserId.eq(user_id))
        .filter(webdav_account::Column::TeamId.is_null())
        .order_by_asc(webdav_account::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Enumerates every WebDAV account owned by the user, including team-linked
/// accounts. Unlike `find_by_user`, this intentionally does not filter `team_id`.
pub async fn find_all_by_user<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
) -> Result<Vec<webdav_account::Model>> {
    WebdavAccount::find()
        .filter(webdav_account::Column::UserId.eq(user_id))
        .order_by_asc(webdav_account::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists all accounts linked to a team, ordered by id.
pub async fn find_by_team<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
) -> Result<Vec<webdav_account::Model>> {
    WebdavAccount::find()
        .filter(webdav_account::Column::TeamId.eq(team_id))
        .order_by_asc(webdav_account::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the user's accounts linked to one team, ordered by id.
pub async fn find_by_team_and_user(
    db: &DatabaseConnection,
    team_id: i64,
    user_id: i64,
) -> Result<Vec<webdav_account::Model>> {
    WebdavAccount::find()
        .filter(webdav_account::Column::TeamId.eq(team_id))
        .filter(webdav_account::Column::UserId.eq(user_id))
        .order_by_asc(webdav_account::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of the user's personal accounts (`team_id` NULL),
/// ordered by id, together with the total matching count.
pub async fn find_by_user_cursor(
    db: &DatabaseConnection,
    user_id: i64,
    limit: PageLimit,
    after: Option<i64>,
) -> Result<CursorPage<webdav_account::Model, IdCursor>> {
    let base = WebdavAccount::find()
        .filter(webdav_account::Column::UserId.eq(user_id))
        .filter(webdav_account::Column::TeamId.is_null());
    webdav_account_id_page(db, base, limit, after).await
}

/// Returns one keyset page of a team's accounts, ordered by id.
pub async fn find_by_team_cursor(
    db: &DatabaseConnection,
    team_id: i64,
    limit: PageLimit,
    after: Option<i64>,
) -> Result<CursorPage<webdav_account::Model, IdCursor>> {
    let base = WebdavAccount::find().filter(webdav_account::Column::TeamId.eq(team_id));
    webdav_account_id_page(db, base, limit, after).await
}

/// Returns one keyset page of the user's accounts linked to one team, ordered by id.
pub async fn find_by_team_and_user_cursor(
    db: &DatabaseConnection,
    team_id: i64,
    user_id: i64,
    limit: PageLimit,
    after: Option<i64>,
) -> Result<CursorPage<webdav_account::Model, IdCursor>> {
    let base = WebdavAccount::find()
        .filter(webdav_account::Column::TeamId.eq(team_id))
        .filter(webdav_account::Column::UserId.eq(user_id));
    webdav_account_id_page(db, base, limit, after).await
}

async fn webdav_account_id_page(
    db: &DatabaseConnection,
    base: sea_orm::Select<WebdavAccount>,
    limit: PageLimit,
    after: Option<i64>,
) -> Result<CursorPage<webdav_account::Model, IdCursor>> {
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base.order_by_asc(webdav_account::Column::Id);
    if let Some(id) = after {
        query = query.filter(cursor::after_id(
            webdav_account::Column::Id,
            id,
            SortOrder::Asc,
        ));
    }
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        IdCursor { id: last.id }
    }))
}

/// Inserts a new WebDAV account from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: webdav_account::ActiveModel,
) -> Result<webdav_account::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given account model's changed fields.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: webdav_account::ActiveModel,
) -> Result<webdav_account::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Replaces a WebDAV password hash only when it has not changed since verification.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn update_password_hash_if_current<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
    current_hash: &str,
    new_hash: &str,
) -> Result<bool> {
    let result = WebdavAccount::update_many()
        .col_expr(webdav_account::Column::PasswordHash, Expr::value(new_hash))
        .filter(webdav_account::Column::Id.eq(account_id))
        .filter(webdav_account::Column::PasswordHash.eq(current_hash))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Deletes a WebDAV account by id; succeeds even when the id is absent.
pub async fn delete(db: &DatabaseConnection, id: i64) -> Result<()> {
    WebdavAccount::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// 批量删除用户的所有 WebDAV 账号
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let res = WebdavAccount::delete_many()
        .filter(webdav_account::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// 批量删除团队的所有 WebDAV 账号，返回删除行数。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<u64> {
    let res = WebdavAccount::delete_many()
        .filter(webdav_account::Column::TeamId.eq(team_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}
