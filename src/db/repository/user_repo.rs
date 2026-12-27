//! 仓储模块：`user_repo`。

use crate::api::pagination::AdminUserSortBy;
use crate::db::repository::cursor::{
    after_id, after_value, decode_cursor_value, encode_cursor_value,
};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::user::{self, Entity as User};
use aster_drive_model::types::{UserRole, UserStatus};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::search_query::{
    escape_like_query, lower_like_condition, mysql_boolean_mode_query, sqlite_fts_match_condition,
    sqlite_match_query,
};
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};
use aster_forge_db::transaction::InTransaction;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend,
    EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select,
    sea_query::{Expr, extension::postgres::PgExpr},
};

const SQLITE_USERS_FTS_TABLE: &str = "users_search_fts";

/// Filters and ordering for the admin user list page.
#[derive(Debug, Clone, Copy)]
pub struct AdminUserListFilters<'a> {
    /// Keyword matched against username or email.
    pub keyword: Option<&'a str>,
    /// Restricts results to this account role.
    pub role: Option<UserRole>,
    /// Restricts results to this account status.
    pub status: Option<UserStatus>,
    /// Result ordering key.
    pub sort_by: AdminUserSortBy,
    /// Result ordering direction.
    pub sort_order: SortOrder,
}

fn user_keyword_like_condition(query: &str) -> Condition {
    Condition::any()
        .add(lower_like_condition(user::Column::Username, query))
        .add(lower_like_condition(user::Column::Email, query))
}

fn user_keyword_condition(backend: DbBackend, query: &str) -> Condition {
    match backend {
        DbBackend::Postgres => {
            let pattern = format!("%{}%", escape_like_query(query));
            Condition::any()
                .add(Expr::col(user::Column::Username).ilike(pattern.clone()))
                .add(Expr::col(user::Column::Email).ilike(pattern))
        }
        DbBackend::MySql => mysql_boolean_mode_query(query)
            .map(|boolean_query| {
                Condition::all().add(Expr::cust_with_exprs(
                    "MATCH(?, ?) AGAINST (? IN BOOLEAN MODE)",
                    [
                        Expr::col(user::Column::Username),
                        Expr::col(user::Column::Email),
                        Expr::val(boolean_query),
                    ],
                ))
            })
            .unwrap_or_else(|| user_keyword_like_condition(query)),
        DbBackend::Sqlite => sqlite_match_query(query)
            .map(|match_query| {
                Condition::all().add(sqlite_fts_match_condition(
                    user::Column::Id,
                    SQLITE_USERS_FTS_TABLE,
                    &match_query,
                ))
            })
            .unwrap_or_else(|| user_keyword_like_condition(query)),
        _ => user_keyword_like_condition(query),
    }
}

/// Finds a user by id.
///
/// Errors with `RecordNotFound` when the account does not exist.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<user::Model> {
    User::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))
}

/// Authorization reads must not materialize unrelated, account-controlled config data.
#[derive(sea_orm::FromQueryResult)]
pub(crate) struct UserAuthorizationFields {
    pub status: UserStatus,
    pub role: UserRole,
    pub session_version: i64,
    pub must_change_password: bool,
}

pub(crate) async fn find_authorization_fields<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<UserAuthorizationFields> {
    User::find_by_id(id)
        .select_only()
        .columns([
            user::Column::Status,
            user::Column::Role,
            user::Column::SessionVersion,
            user::Column::MustChangePassword,
        ])
        .into_model::<UserAuthorizationFields>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))
}

/// Finds a user by id with an exclusive row lock on PostgreSQL and MySQL.
///
/// Other backends fall back to an unlocked read. Errors with `RecordNotFound` when the
/// account does not exist.
pub async fn lock_by_id<C: InTransaction>(db: &C, id: i64) -> Result<user::Model> {
    User::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))
}

/// Lists the users with the given ids; unknown ids are simply absent from the result.
pub async fn find_by_ids<C: ConnectionTrait>(db: &C, ids: &[i64]) -> Result<Vec<user::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }

    User::find()
        .filter(user::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Public identity projection only: do not load password/config/profile payloads for file lists.
pub async fn find_public_display_names<C: ConnectionTrait>(
    db: &C,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    use aster_drive_model::entities::user_profile;
    use sea_orm::{JoinType, RelationTrait};
    let ids = ids
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut names = std::collections::HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(400) {
        let rows = User::find()
            .select_only()
            .column(user::Column::Id)
            .column(user::Column::Username)
            .column(user_profile::Column::DisplayName)
            .join(JoinType::LeftJoin, user_profile::Relation::User.def().rev())
            .filter(user::Column::Id.is_in(chunk.iter().copied()))
            .into_tuple::<(i64, String, Option<String>)>()
            .all(db)
            .await?;
        for (id, username, display_name) in rows {
            names.insert(
                id,
                display_name
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(username),
            );
        }
    }
    Ok(names)
}

/// Finds a user by exact username.
pub async fn find_by_username<C: ConnectionTrait>(
    db: &C,
    username: &str,
) -> Result<Option<user::Model>> {
    User::find()
        .filter(user::Column::Username.eq(username))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a user by exact email address.
pub async fn find_by_email<C: ConnectionTrait>(db: &C, email: &str) -> Result<Option<user::Model>> {
    User::find()
        .filter(user::Column::Email.eq(email))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a user whose pending, not yet confirmed email matches exactly.
pub async fn find_by_pending_email<C: ConnectionTrait>(
    db: &C,
    email: &str,
) -> Result<Option<user::Model>> {
    User::find()
        .filter(user::Column::PendingEmail.eq(email))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// The existing identity a new account collided with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityConflict {
    /// Another account already uses the username.
    Username,
    /// Another account uses the email as its address or pending address.
    Email,
}

/// Finds the committed account that a new `username`/`email` collides with.
///
/// Called after an account insert was rejected, inside the caller's transaction. On MySQL the
/// transaction's REPEATABLE READ snapshot predates a concurrently committed winner, so plain
/// reads would not see it; a locking read (`FOR SHARE`) on PostgreSQL and MySQL reads the
/// latest committed version. SQLite serializes writers and has no row locks.
pub async fn find_identity_conflict<C: ConnectionTrait>(
    db: &C,
    username: &str,
    email: &str,
) -> Result<Option<IdentityConflict>> {
    let current = |query: Select<User>| match db.get_database_backend() {
        DbBackend::Postgres | DbBackend::MySql => query.lock_shared(),
        _ => query,
    };
    if current(User::find().filter(user::Column::Username.eq(username)))
        .one(db)
        .await
        .map_err(AsterError::from)?
        .is_some()
    {
        return Ok(Some(IdentityConflict::Username));
    }
    let email_taken = current(
        User::find().filter(
            Condition::any()
                .add(user::Column::Email.eq(email))
                .add(user::Column::PendingEmail.eq(email)),
        ),
    )
    .one(db)
    .await
    .map_err(AsterError::from)?
    .is_some();
    Ok(email_taken.then_some(IdentityConflict::Email))
}

/// Lists every user, ordered by id ascending.
pub async fn find_all<C: ConnectionTrait>(db: &C) -> Result<Vec<user::Model>> {
    User::find()
        .order_by_asc(user::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the users assigned to a policy group, ordered by id ascending.
pub async fn find_by_policy_group<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
) -> Result<Vec<user::Model>> {
    User::find()
        .filter(user::Column::PolicyGroupId.eq(policy_group_id))
        .order_by_asc(user::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Counts the users assigned to a policy group.
pub async fn count_by_policy_group<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
) -> Result<u64> {
    User::find()
        .filter(user::Column::PolicyGroupId.eq(policy_group_id))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts users holding the given role.
pub async fn count_by_role<C: ConnectionTrait>(db: &C, role: UserRole) -> Result<u64> {
    User::find()
        .filter(user::Column::Role.eq(role))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts users holding the given role that are not assigned to any policy group.
pub async fn count_unassigned_by_role<C: ConnectionTrait>(db: &C, role: UserRole) -> Result<u64> {
    User::find()
        .filter(user::Column::Role.eq(role))
        .filter(user::Column::PolicyGroupId.is_null())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Assigns every user without a policy group to the given group, returning the updated
/// row count.
pub async fn assign_policy_group_to_unassigned<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64> {
    let result = User::update_many()
        .col_expr(
            user::Column::PolicyGroupId,
            Expr::value(Some(policy_group_id)),
        )
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::PolicyGroupId.is_null())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Moves every user from one policy group to another, returning the updated row count.
pub async fn migrate_policy_group_assignments<C: ConnectionTrait>(
    db: &C,
    source_group_id: i64,
    target_group_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64> {
    let result = User::update_many()
        .col_expr(
            user::Column::PolicyGroupId,
            Expr::value(Some(target_group_id)),
        )
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::PolicyGroupId.eq(source_group_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Returns one admin cursor page of users with the applied filters, ordering
/// and the filtered total count.
pub async fn find_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    filters: &AdminUserListFilters<'_>,
) -> Result<CursorPage<user::Model, StringIdCursor>> {
    let backend = db.get_database_backend();
    let keyword = filters
        .keyword
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty());

    let mut base = User::find();
    if let Some(keyword) = keyword {
        base = base.filter(user_keyword_condition(backend, keyword));
    }
    if let Some(role) = filters.role {
        base = base.filter(user::Column::Role.eq(role));
    }
    if let Some(status) = filters.status {
        base = base.filter(user::Column::Status.eq(status));
    }

    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    let mut q = base;
    if let Some((value, id)) = cursor {
        q = q.filter(admin_user_after(
            filters.sort_by,
            filters.sort_order,
            &value,
            id,
        )?);
    }
    let items = apply_admin_user_sort(q, filters.sort_by, filters.sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let sort_by = filters.sort_by;
    Ok(CursorPage::from_overfetch(items, total, limit, |model| {
        StringIdCursor {
            value: admin_user_cursor_value(model, sort_by),
            id: model.id,
        }
    }))
}

fn admin_user_after(
    sort_by: AdminUserSortBy,
    order: SortOrder,
    value: &str,
    id: i64,
) -> Result<Condition> {
    Ok(match sort_by {
        AdminUserSortBy::Id => {
            let _: i64 = decode_cursor_value(value, "admin user")?;
            after_id(user::Column::Id, id, order)
        }
        AdminUserSortBy::Username => {
            let value = decode_cursor_value::<String>(value, "admin user")?;
            after_value(user::Column::Username, user::Column::Id, value, id, order)
        }
        AdminUserSortBy::Email => {
            let value = decode_cursor_value::<String>(value, "admin user")?;
            after_value(user::Column::Email, user::Column::Id, value, id, order)
        }
        AdminUserSortBy::Role => {
            let value = decode_cursor_value::<UserRole>(value, "admin user")?;
            after_value(user::Column::Role, user::Column::Id, value, id, order)
        }
        AdminUserSortBy::Status => {
            let value = decode_cursor_value::<UserStatus>(value, "admin user")?;
            after_value(user::Column::Status, user::Column::Id, value, id, order)
        }
        AdminUserSortBy::StorageUsed => {
            let value = decode_cursor_value::<i64>(value, "admin user")?;
            after_value(
                user::Column::StorageUsed,
                user::Column::Id,
                value,
                id,
                order,
            )
        }
        AdminUserSortBy::StorageQuota => {
            let value = decode_cursor_value::<i64>(value, "admin user")?;
            after_value(
                user::Column::StorageQuota,
                user::Column::Id,
                value,
                id,
                order,
            )
        }
        AdminUserSortBy::CreatedAt => {
            let value = decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "admin user")?;
            after_value(user::Column::CreatedAt, user::Column::Id, value, id, order)
        }
        AdminUserSortBy::UpdatedAt => {
            let value = decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "admin user")?;
            after_value(user::Column::UpdatedAt, user::Column::Id, value, id, order)
        }
    })
}

fn admin_user_cursor_value(model: &user::Model, sort_by: AdminUserSortBy) -> String {
    match sort_by {
        AdminUserSortBy::Id => encode_cursor_value(&model.id),
        AdminUserSortBy::Username => encode_cursor_value(&model.username),
        AdminUserSortBy::Email => encode_cursor_value(&model.email),
        AdminUserSortBy::Role => encode_cursor_value(&model.role),
        AdminUserSortBy::Status => encode_cursor_value(&model.status),
        AdminUserSortBy::StorageUsed => encode_cursor_value(&model.storage_used),
        AdminUserSortBy::StorageQuota => encode_cursor_value(&model.storage_quota),
        AdminUserSortBy::CreatedAt => encode_cursor_value(&model.created_at),
        AdminUserSortBy::UpdatedAt => encode_cursor_value(&model.updated_at),
    }
}

fn apply_admin_user_sort(
    query: Select<User>,
    sort_by: AdminUserSortBy,
    sort_order: SortOrder,
) -> Select<User> {
    match sort_by {
        AdminUserSortBy::Id => order_by_column(query, user::Column::Id, sort_order),
        AdminUserSortBy::Username => {
            order_by_column_with_id(query, user::Column::Username, sort_order, user::Column::Id)
        }
        AdminUserSortBy::Email => {
            order_by_column_with_id(query, user::Column::Email, sort_order, user::Column::Id)
        }
        AdminUserSortBy::Role => {
            order_by_column_with_id(query, user::Column::Role, sort_order, user::Column::Id)
        }
        AdminUserSortBy::Status => {
            order_by_column_with_id(query, user::Column::Status, sort_order, user::Column::Id)
        }
        AdminUserSortBy::StorageUsed => order_by_column_with_id(
            query,
            user::Column::StorageUsed,
            sort_order,
            user::Column::Id,
        ),
        AdminUserSortBy::StorageQuota => order_by_column_with_id(
            query,
            user::Column::StorageQuota,
            sort_order,
            user::Column::Id,
        ),
        AdminUserSortBy::CreatedAt => {
            order_by_column_with_id(query, user::Column::CreatedAt, sort_order, user::Column::Id)
        }
        AdminUserSortBy::UpdatedAt => {
            order_by_column_with_id(query, user::Column::UpdatedAt, sort_order, user::Column::Id)
        }
    }
}

/// Counts every user account.
pub async fn count_all<C: ConnectionTrait>(db: &C) -> Result<u64> {
    User::find().count(db).await.map_err(AsterError::from)
}

/// 按状态统计用户数
pub async fn count_by_status(db: &DatabaseConnection, status: UserStatus) -> Result<u64> {
    User::find()
        .filter(user::Column::Status.eq(status))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Inserts a new user row.
pub async fn create<C: ConnectionTrait>(db: &C, model: user::ActiveModel) -> Result<user::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Deletes a user row by id.
///
/// Errors with `RecordNotFound` when no row with the id exists.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = User::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("user #{id}")));
    }
    Ok(())
}

/// Replaces a password hash only when the persisted hash still matches the value that was
/// verified. This prevents a progressive rehash from overwriting a concurrent password change.
pub async fn update_password_hash_if_current<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    current_hash: &str,
    new_hash: &str,
) -> Result<bool> {
    let result = User::update_many()
        .col_expr(user::Column::PasswordHash, Expr::value(new_hash))
        .filter(user::Column::Id.eq(user_id))
        .filter(user::Column::PasswordHash.eq(current_hash))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// 检查用户配额是否足够。quota=0 表示不限。
///
/// 注意：这只是 fast-fail 预检，并发场景下两个请求可能同时通过此检查后超额。
/// 真正的原子保证在 [`update_storage_used`] 内通过 SQL CAS 完成。
pub async fn check_quota<C: ConnectionTrait>(db: &C, user_id: i64, needed_size: i64) -> Result<()> {
    let user = find_by_id(db, user_id).await?;
    let projected_storage_used = user.storage_used.checked_add(needed_size).ok_or_else(|| {
        AsterError::internal_error(format!(
            "user storage usage overflow: used {}, delta {}",
            user.storage_used, needed_size
        ))
    })?;
    if user.storage_quota > 0 && projected_storage_used > user.storage_quota {
        return Err(AsterError::storage_quota_exceeded(format!(
            "quota {}, used {}, need {}",
            user.storage_quota, user.storage_used, needed_size
        )));
    }
    Ok(())
}

/// 原子更新用户已用配额。
///
/// 正向增量（delta > 0）受配额上限保护：SQL 层用 `WHERE storage_used + delta <= storage_quota`
/// 做 compare-and-swap，并发请求中只有不超额的才会成功提交。
///
/// 配额超额时返回 [`AsterError::storage_quota_exceeded`]，记录不存在时返回
/// [`AsterError::record_not_found`]，调用方需要根据错误类型区分处理。
pub async fn update_storage_used<C: ConnectionTrait>(db: &C, id: i64, delta: i64) -> Result<()> {
    let expr = if delta >= 0 {
        Expr::col(user::Column::StorageUsed).add(delta)
    } else {
        let decrement_by = -delta;
        Expr::case(Expr::col(user::Column::StorageUsed).lt(decrement_by), 0)
            .finally(Expr::col(user::Column::StorageUsed).sub(decrement_by))
            .into()
    };

    let mut query = User::update_many()
        .col_expr(user::Column::StorageUsed, expr)
        .filter(user::Column::Id.eq(id));

    if delta >= 0 {
        // 正向增量必须满足：quota=0（不限）或 used + delta <= quota
        query = query.filter(
            Condition::any().add(user::Column::StorageQuota.eq(0)).add(
                Expr::col(user::Column::StorageUsed)
                    .add(delta)
                    .lte(Expr::col(user::Column::StorageQuota)),
            ),
        );
    }

    let result = query.exec(db).await.map_err(AsterError::from)?;

    if result.rows_affected == 0 {
        // 0 行受影响有两种可能：用户不存在，或者并发场景下 CAS 失败（超配额）
        if delta >= 0 {
            let user = find_by_id(db, id).await?;
            let projected_storage_used = user.storage_used.checked_add(delta).ok_or_else(|| {
                AsterError::internal_error(format!(
                    "user storage usage overflow: used {}, delta {}",
                    user.storage_used, delta
                ))
            })?;
            if user.storage_quota > 0 && projected_storage_used > user.storage_quota {
                return Err(AsterError::storage_quota_exceeded(format!(
                    "quota {}, used {}, need {}",
                    user.storage_quota, user.storage_used, delta
                )));
            }
        }
        return Err(AsterError::record_not_found(format!("user #{id}")));
    }

    Ok(())
}

/// Overwrites a user's recorded storage usage in bytes.
///
/// Errors with `RecordNotFound` when the account does not exist.
pub async fn set_storage_used<C: ConnectionTrait>(db: &C, id: i64, value: i64) -> Result<()> {
    let result = User::update_many()
        .col_expr(user::Column::StorageUsed, Expr::value(value))
        .filter(user::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;

    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("user #{id}")));
    }

    Ok(())
}

/// Lock only the quota counter before reconciliation's first consistent read.
/// An UPDATE also takes SQLite's writer lock; unlike quota charging it does not
/// reject accounts whose recorded usage already exceeds their quota.
pub(crate) async fn lock_storage_used<C: ConnectionTrait>(db: &C, id: i64) -> Result<Option<i64>> {
    User::update_many()
        .col_expr(
            user::Column::StorageUsed,
            Expr::col(user::Column::StorageUsed),
        )
        .filter(user::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    User::find_by_id(id)
        .select_only()
        .column(user::Column::StorageUsed)
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Atomically advances the account generation without wrapping, saturating, or overwriting a
/// concurrent revocation. Call inside the transaction containing the security change and purge.
///
/// # Errors
/// Returns the database error, missing-account error, or an internal error for an exhausted or
/// corrupt generation. The caller must roll back the encompassing security change on failure.
pub async fn bump_session_version<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = User::update_many()
        .col_expr(
            user::Column::SessionVersion,
            Expr::col(user::Column::SessionVersion).add(1i64),
        )
        .filter(user::Column::Id.eq(id))
        .filter(user::Column::SessionVersion.gte(0i64))
        .filter(user::Column::SessionVersion.lt(i64::MAX))
        .exec(db)
        .await
        .map_err(AsterError::from)?;

    if result.rows_affected == 0 {
        find_by_id(db, id).await?;
        return Err(AsterError::internal_error(
            "session version exhausted or invalid",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::api_error_code::ApiErrorCode;
    use sea_orm::{DbBackend, QueryTrait};

    #[test]
    fn postgres_user_keyword_condition_uses_ilike() {
        let sql: String = format!(
            "{}",
            User::find()
                .filter(user_keyword_condition(DbBackend::Postgres, "alice"))
                .build(DbBackend::Postgres)
        );

        assert!(
            sql.as_str().contains(r#""username" ILIKE '%alice%'"#),
            "{sql}"
        );
        assert!(sql.as_str().contains(r#""email" ILIKE '%alice%'"#), "{sql}");
    }

    #[test]
    fn mysql_user_keyword_condition_uses_match_against() {
        let sql: String = format!(
            "{}",
            User::find()
                .filter(user_keyword_condition(DbBackend::MySql, "alice"))
                .build(DbBackend::MySql)
        );

        assert!(sql.as_str().contains("MATCH("), "{sql}");
        assert!(sql.as_str().contains("`username`"), "{sql}");
        assert!(sql.as_str().contains("`email`"), "{sql}");
        assert!(
            sql.as_str()
                .contains(r#"AGAINST ('\"alice\"' IN BOOLEAN MODE)"#),
            "{sql}"
        );
    }

    #[test]
    fn mysql_user_keyword_condition_falls_back_to_like_for_punctuation() {
        let sql: String = format!(
            "{}",
            User::find()
                .filter(user_keyword_condition(DbBackend::MySql, "end-u"))
                .build(DbBackend::MySql)
        );

        assert!(!sql.as_str().contains("MATCH("), "{sql}");
        assert!(
            sql.as_str().contains("LOWER(`username`) LIKE '%end-u%'"),
            "{sql}"
        );
        assert!(
            sql.as_str().contains("LOWER(`email`) LIKE '%end-u%'"),
            "{sql}"
        );
    }

    /// `lock_by_id` takes the row lock through Forge's `LockingSelect` on PostgreSQL and
    /// MySQL; SQLite has no row locks.
    #[tokio::test]
    async fn lock_by_id_locks_on_server_backends() {
        for (backend, locks) in [
            (DbBackend::Postgres, true),
            (DbBackend::MySql, true),
            (DbBackend::Sqlite, false),
        ] {
            let mut db =
                sea_orm::MockDatabase::new(backend).append_query_results([vec![identity_row(42)]]);
            if backend == DbBackend::Postgres {
                // Forge's `commit` probes a PostgreSQL transaction before COMMIT.
                db = db.append_exec_results([sea_orm::MockExecResult::default()]);
            }
            let db = db.into_connection();
            let locked = aster_forge_db::transaction::with_transaction(&db, async |txn| {
                lock_by_id(txn, 42).await
            })
            .await
            .expect("mock lock should return the row");
            assert_eq!(locked.id, 42);
            let statements: Vec<String> = db
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(|statement| statement.sql.clone())
                .collect();
            assert_eq!(
                statements
                    .iter()
                    .any(|sql| sql.as_str().contains("FOR UPDATE")),
                locks,
                "{backend:?}: {statements:?}"
            );
        }
    }

    #[test]
    fn postgres_update_storage_used_sql_is_valid() {
        let sql: String = format!(
            "{}",
            User::update_many()
                .col_expr(
                    user::Column::StorageUsed,
                    Expr::col(user::Column::StorageUsed).add(1i64),
                )
                .filter(user::Column::Id.eq(7))
                .build(DbBackend::Postgres)
        );

        assert!(
            sql.as_str()
                .contains(r#""storage_used" = "storage_used" + 1"#),
            "{sql}"
        );
        assert!(sql.as_str().contains(r#"WHERE "users"."id" = 7"#), "{sql}");
    }

    #[test]
    fn postgres_bump_session_version_sql_is_valid() {
        let sql: String = format!(
            "{}",
            User::update_many()
                .col_expr(
                    user::Column::SessionVersion,
                    Expr::col(user::Column::SessionVersion).add(1i64),
                )
                .filter(user::Column::Id.eq(9))
                .build(DbBackend::Postgres)
        );

        assert!(
            sql.as_str()
                .contains(r#""session_version" = "session_version" + 1"#),
            "{sql}"
        );
        assert!(sql.as_str().contains(r#"WHERE "users"."id" = 9"#), "{sql}");
    }

    fn identity_row(id: i64) -> user::Model {
        let now = chrono::Utc::now();
        user::Model {
            id,
            username: format!("user{id}"),
            email: format!("user{id}@example.com"),
            password_hash: "x".to_string(),
            role: UserRole::User,
            status: UserStatus::Active,
            must_change_password: false,
            session_version: 1,
            email_verified_at: Some(now),
            pending_email: None,
            storage_used: 0,
            storage_quota: 0,
            policy_group_id: None,
            created_at: now,
            updated_at: now,
            config: None,
        }
    }

    /// Runs `find_identity_conflict` against canned lookup results and returns the outcome
    /// with the SQL it issued.
    async fn identity_conflict_with_results(
        backend: DbBackend,
        results: Vec<Vec<user::Model>>,
    ) -> (Option<IdentityConflict>, Vec<String>) {
        let db = sea_orm::MockDatabase::new(backend)
            .append_query_results(results)
            .into_connection();
        let conflict = find_identity_conflict(&db, "alice", "alice@example.com")
            .await
            .expect("mock lookups should succeed");
        let statements = db
            .into_transaction_log()
            .iter()
            .flat_map(|transaction| transaction.statements())
            .map(|statement| statement.sql.clone())
            .collect();
        (conflict, statements)
    }

    #[tokio::test]
    async fn identity_conflict_prefers_username_and_skips_the_email_lookup() {
        let (conflict, statements) =
            identity_conflict_with_results(DbBackend::Sqlite, vec![vec![identity_row(1)]]).await;

        assert_eq!(conflict, Some(IdentityConflict::Username));
        assert_eq!(statements.len(), 1, "{statements:?}");
        assert!(
            statements[0].as_str().contains(r#""username" = ?"#),
            "{statements:?}"
        );
    }

    #[tokio::test]
    async fn identity_conflict_matches_email_or_pending_email_in_one_lookup() {
        let (conflict, statements) = identity_conflict_with_results(
            DbBackend::Sqlite,
            vec![Vec::new(), vec![identity_row(2)]],
        )
        .await;

        assert_eq!(conflict, Some(IdentityConflict::Email));
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(
            statements[1].as_str().contains(r#""email" = ?"#),
            "{statements:?}"
        );
        assert!(
            statements[1]
                .as_str()
                .contains(r#" OR "users"."pending_email" = ?"#),
            "{statements:?}"
        );
    }

    #[tokio::test]
    async fn identity_conflict_reports_none_when_neither_lookup_matches() {
        let (conflict, statements) =
            identity_conflict_with_results(DbBackend::Sqlite, vec![Vec::new(), Vec::new()]).await;

        assert_eq!(conflict, None);
        assert_eq!(statements.len(), 2, "{statements:?}");
    }

    #[tokio::test]
    async fn identity_conflict_lookups_lock_shared_only_on_server_databases() {
        for (backend, lock) in [
            (DbBackend::Postgres, Some("FOR SHARE")),
            (DbBackend::MySql, Some("LOCK IN SHARE MODE")),
            (DbBackend::Sqlite, None),
        ] {
            let (_, statements) =
                identity_conflict_with_results(backend, vec![Vec::new(), Vec::new()]).await;

            assert_eq!(statements.len(), 2, "{backend:?}: {statements:?}");
            for sql in &statements {
                match lock {
                    Some(lock) => assert!(sql.ends_with(lock), "{backend:?}: {sql}"),
                    None => assert!(!sql.as_str().contains("FOR "), "{backend:?}: {sql}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn identity_conflict_propagates_lookup_failures() {
        for results in [Vec::new(), vec![Vec::<user::Model>::new()]] {
            let lookups = results.len();
            let db = sea_orm::MockDatabase::new(DbBackend::Sqlite)
                .append_query_results(results)
                .append_query_errors([sea_orm::DbErr::Custom("lookup failed".to_string())])
                .into_connection();

            let error = find_identity_conflict(&db, "alice", "alice@example.com")
                .await
                .expect_err("a failed lookup must not read as no conflict");
            assert_eq!(
                error.api_error_code(),
                ApiErrorCode::DatabaseError,
                "{lookups}"
            );
        }
    }
}
