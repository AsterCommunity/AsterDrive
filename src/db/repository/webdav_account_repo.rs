//! 仓储模块：`webdav_account_repo`。

use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    QueryFilter, QueryOrder, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::folder;
use aster_drive_model::entities::webdav_account::{self, Entity as WebdavAccount};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::pagination::fetch_offset_page;

/// Loads a WebDAV account by id, returning `record_not_found` when absent.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<webdav_account::Model> {
    WebdavAccount::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("webdav_account #{id}")))
}

/// Current credential facts for request admission and transactional publication.
pub(crate) async fn find_for_authorization<C: ConnectionTrait>(
    db: &C,
    id: i64,
    for_update: bool,
) -> Result<Option<webdav_account::Model>> {
    let query = WebdavAccount::find_by_id(id);
    let query = if for_update {
        query.for_update_on(db.get_database_backend())
    } else {
        query
    };
    query.one(db).await.map_err(AsterError::from)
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

/// Returns one offset page of the user's personal accounts (team_id NULL),
/// ordered by id, together with the total matching count.
pub async fn find_by_user_paginated(
    db: &DatabaseConnection,
    user_id: i64,
    limit: u64,
    offset: u64,
) -> Result<(Vec<webdav_account::Model>, u64)> {
    fetch_offset_page(
        db,
        WebdavAccount::find()
            .filter(webdav_account::Column::UserId.eq(user_id))
            .filter(webdav_account::Column::TeamId.is_null())
            .order_by_asc(webdav_account::Column::Id),
        limit,
        offset,
    )
    .await
}

/// Returns one offset page of a team's accounts, ordered by id, together with
/// the total matching count.
pub async fn find_by_team_paginated(
    db: &DatabaseConnection,
    team_id: i64,
    limit: u64,
    offset: u64,
) -> Result<(Vec<webdav_account::Model>, u64)> {
    fetch_offset_page(
        db,
        WebdavAccount::find()
            .filter(webdav_account::Column::TeamId.eq(team_id))
            .order_by_asc(webdav_account::Column::Id),
        limit,
        offset,
    )
    .await
}

/// Returns one offset page of the user's accounts linked to one team, ordered
/// by id, together with the total matching count.
pub async fn find_by_team_and_user_paginated(
    db: &DatabaseConnection,
    team_id: i64,
    user_id: i64,
    limit: u64,
    offset: u64,
) -> Result<(Vec<webdav_account::Model>, u64)> {
    fetch_offset_page(
        db,
        WebdavAccount::find()
            .filter(webdav_account::Column::TeamId.eq(team_id))
            .filter(webdav_account::Column::UserId.eq(user_id))
            .order_by_asc(webdav_account::Column::Id),
        limit,
        offset,
    )
    .await
}

/// Inserts a new WebDAV account from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: webdav_account::ActiveModel,
) -> Result<webdav_account::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given account model's changed fields.
pub async fn update(
    db: &DatabaseConnection,
    model: webdav_account::ActiveModel,
) -> Result<webdav_account::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Replaces a WebDAV password hash only when it has not changed since verification.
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

/// Points the accounts mounted at the folder `from` at `to` and returns their usernames. The
/// workspace filter lets both statements use an index, so they lock only that workspace's accounts.
pub(crate) async fn rebind_root_folder<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    from: &Locked<'_, folder::Model>,
    to: &Locked<'_, folder::Model>,
) -> Result<Vec<String>> {
    let workspace = match (from.team_id, from.owner_user_id) {
        (Some(team_id), _) => Condition::all().add(webdav_account::Column::TeamId.eq(team_id)),
        (None, Some(user_id)) => Condition::all()
            .add(webdav_account::Column::UserId.eq(user_id))
            .add(webdav_account::Column::TeamId.is_null()),
        (None, None) => return Err(AsterError::internal_error("folder has no workspace")),
    };
    let mounted = workspace.add(webdav_account::Column::RootFolderId.eq(from.id));
    let accounts = WebdavAccount::find()
        .filter(mounted.clone())
        .all_for_update(txn)
        .await
        .map_err(AsterError::from)?;
    WebdavAccount::update_many()
        .col_expr(
            webdav_account::Column::RootFolderId,
            Expr::value(Some(to.id)),
        )
        .filter(mounted)
        .exec(txn)
        .await
        .map_err(AsterError::from)?;
    Ok(accounts
        .iter()
        .map(|account| account.username.clone())
        .collect())
}

/// 批量删除用户的所有 WebDAV 账号
pub async fn delete_all_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let res = WebdavAccount::delete_many()
        .filter(webdav_account::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// 批量删除团队的所有 WebDAV 账号，返回删除行数。
pub async fn delete_all_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<u64> {
    let res = WebdavAccount::delete_many()
        .filter(webdav_account::Column::TeamId.eq(team_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}
