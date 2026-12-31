//! 仓储模块：`user_repo`。
//!
//! # 分阶段接入 AsterForge 账号表
//!
//! AsterForge 的 `aster_forge_auth_accounts` 拥有账号身份字段（用户名、邮箱、密码 hash、
//! 状态、邮箱验证状态、会话代）。按 id 的账号读取、写入与认证流程迁移仍由后续认证流程
//! issue（#875/#878–#883）完成；本模块当前承载：
//! - 管理员账号列表（[`find_cursor`]）：经 Forge `AccountStore` 排序/分页/搜索，资料字段读
//!   `account_profiles`；
//! - 公开显示名（[`find_public_display_names`]）：经 `AccountStore` 取用户名并合并
//!   `account_profiles.display_name`；
//! - 账号与 profile 的联合投影（`user::Model`）读取。
//!
//! 产品查询不拼 `aster_forge_auth_accounts` 的 SQL：需要账号条件的查询通过
//! `AccountFilter::restrict` 交给 Forge 提供的子查询构造器。

use std::collections::{BTreeSet, HashMap};

use crate::api::pagination::AdminUserSortBy;
use crate::db::repository::account_profile_repo;
use crate::db::repository::cursor::{decode_cursor_value, encode_cursor_value};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::account_profile;
use aster_drive_model::entities::user;
use aster_drive_model::types::{UserEmailStanding, UserRole, UserStatus};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::{
    Account, AccountCursor, AccountFilter, AccountOrder, AccountPageQuery, AccountScope,
    AccountSearch, AccountSortKey, AccountSortValue, AccountStatus, AccountStore, EmailStanding,
    StandingKind,
};
use aster_forge_db::sort::after_value;
use aster_forge_db::sort::order_by_column_with_id;
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect,
};

/// Filters and ordering for the admin user list page.
#[derive(Debug, Clone, Copy)]
pub struct AdminUserListFilters<'a> {
    /// Keyword matched against username or email by Forge's account search.
    pub keyword: Option<&'a str>,
    /// Restricts results to this account role (`account_profiles.role`).
    pub role: Option<UserRole>,
    /// Restricts results to this account status (Forge account status).
    pub status: Option<UserStatus>,
    /// Restricts results to accounts whose address has this standing.
    pub standing: Option<UserEmailStanding>,
    /// Result ordering key.
    pub sort_by: AdminUserSortBy,
    /// Result ordering direction.
    pub sort_order: SortOrder,
}

pub(crate) fn account_status_of(status: UserStatus) -> AccountStatus {
    match status {
        UserStatus::Active => AccountStatus::Active,
        UserStatus::Disabled => AccountStatus::Disabled,
    }
}

/// Maps Forge's standing to Drive's API projection.
pub(crate) fn user_email_standing(standing: EmailStanding) -> UserEmailStanding {
    match standing {
        EmailStanding::AwaitingActivation => UserEmailStanding::AwaitingActivation,
        EmailStanding::Unchecked => UserEmailStanding::Unchecked,
        EmailStanding::Assumed => UserEmailStanding::Assumed,
        EmailStanding::Proven { .. } => UserEmailStanding::Proven,
    }
}

/// Maps Drive's standing filter to Forge's account filter value.
pub(crate) fn account_standing(standing: UserEmailStanding) -> StandingKind {
    match standing {
        UserEmailStanding::AwaitingActivation => StandingKind::AwaitingActivation,
        UserEmailStanding::Unchecked => StandingKind::Unchecked,
        UserEmailStanding::Assumed => StandingKind::Assumed,
        UserEmailStanding::Proven => StandingKind::Proven,
    }
}

fn user_status_of(status: AccountStatus) -> UserStatus {
    match status {
        AccountStatus::Active => UserStatus::Active,
        AccountStatus::Disabled => UserStatus::Disabled,
    }
}

/// Projects a Forge account and its product profile into Drive's internal user shape.
///
/// The account fields come from Forge's locked/read [`Account`]; product fields come from the
/// `account_profiles` row (defaults when absent). `password_hash` and `pending_email` are not
/// readable from Forge's public API and stay empty/`None` here; legacy auth flows still read
/// them from the legacy path until their adoption issues land.
pub(crate) fn user_from_account(
    account: &Account,
    profile: Option<&account_profile::Model>,
) -> user::Model {
    let id = account.id().get();
    let created_at = profile.map_or_else(|| account.created_at(), |profile| profile.created_at);
    let updated_at = profile.map_or_else(|| account.created_at(), |profile| profile.updated_at);
    let standing = account.standing();
    let email_standing = user_email_standing(standing);
    let email_verified_at = match standing {
        EmailStanding::Proven { at } => Some(at),
        EmailStanding::Assumed => Some(account.created_at()),
        EmailStanding::Unchecked | EmailStanding::AwaitingActivation => None,
    };
    let session_version = i64::try_from(account.session_version().value()).unwrap_or(i64::MAX);
    user::Model {
        id,
        username: account.username().to_owned(),
        email: account.email().to_owned(),
        password_hash: String::new(),
        role: profile.map_or(UserRole::User, |profile| profile.role),
        status: user_status_of(account.status()),
        must_change_password: account.must_change_password(),
        has_password: account.has_password(),
        session_version,
        email_standing,
        email_verified_at,
        pending_email: None,
        storage_used: profile.map_or(0, |profile| profile.storage_used),
        storage_quota: profile.map_or(0, |profile| profile.storage_quota),
        policy_group_id: profile.and_then(|profile| profile.policy_group_id),
        created_at,
        updated_at,
        config: profile.and_then(|profile| profile.config.clone()),
    }
}

fn account_sort_key_of(sort_by: AdminUserSortBy) -> Option<AccountSortKey> {
    match sort_by {
        AdminUserSortBy::Id => Some(AccountSortKey::Id),
        AdminUserSortBy::Username => Some(AccountSortKey::Username),
        AdminUserSortBy::Email => Some(AccountSortKey::Email),
        AdminUserSortBy::Status => Some(AccountSortKey::Status),
        AdminUserSortBy::CreatedAt => Some(AccountSortKey::CreatedAt),
        AdminUserSortBy::Role
        | AdminUserSortBy::StorageUsed
        | AdminUserSortBy::StorageQuota
        | AdminUserSortBy::UpdatedAt => None,
    }
}

/// Decodes a client [`StringIdCursor`] into Forge's [`AccountCursor`] for the requested sort.
fn decode_account_cursor(
    value: &str,
    id: i64,
    sort_by: AdminUserSortBy,
    direction: SortOrder,
) -> Result<AccountCursor> {
    let sort_value = match sort_by {
        AdminUserSortBy::Id => {
            let _: i64 = decode_cursor_value(value, "admin user")?;
            AccountSortValue::Id
        }
        AdminUserSortBy::Username => {
            AccountSortValue::Username(decode_cursor_value::<String>(value, "admin user")?)
        }
        AdminUserSortBy::Email => {
            AccountSortValue::Email(Some(decode_cursor_value::<String>(value, "admin user")?))
        }
        AdminUserSortBy::Status => {
            let status = decode_cursor_value::<UserStatus>(value, "admin user")?;
            let stored = match status {
                UserStatus::Active => AccountStatus::Active.as_str(),
                UserStatus::Disabled => AccountStatus::Disabled.as_str(),
            };
            AccountSortValue::Status(stored.to_owned())
        }
        AdminUserSortBy::CreatedAt => {
            AccountSortValue::CreatedAt(decode_cursor_value::<DateTime<Utc>>(value, "admin user")?)
        }
        AdminUserSortBy::Role
        | AdminUserSortBy::StorageUsed
        | AdminUserSortBy::StorageQuota
        | AdminUserSortBy::UpdatedAt => {
            return Err(AsterError::validation_error(
                "sort key is ordered by account_profiles, not the account store",
            ));
        }
    };
    Ok(AccountCursor {
        direction,
        value: sort_value,
        id: AccountId::new(id),
    })
}

/// Encodes a Forge [`AccountCursor`] into the API's [`StringIdCursor`] shape.
pub(crate) fn encode_account_cursor(cursor: &AccountCursor) -> StringIdCursor {
    let value = match &cursor.value {
        AccountSortValue::Id => encode_cursor_value(&cursor.id.get()),
        AccountSortValue::Username(username) => encode_cursor_value(username),
        AccountSortValue::Email(email) => encode_cursor_value(email),
        AccountSortValue::Status(status) => encode_cursor_value(status),
        AccountSortValue::CreatedAt(created_at) => encode_cursor_value(created_at),
    };
    StringIdCursor {
        value,
        id: cursor.id.get(),
    }
}

pub(crate) fn cursor_search(keyword: Option<&str>) -> Result<Option<AccountSearch>> {
    let Some(keyword) = keyword.map(str::trim).filter(|keyword| !keyword.is_empty()) else {
        return Ok(None);
    };
    match AccountSearch::username_or_email(keyword) {
        Some(search) => Ok(Some(search)),
        None => Err(AsterError::validation_error(
            "admin user keyword must be at most 254 bytes",
        )),
    }
}

/// Returns one admin cursor page of accounts with the applied filters, ordering
/// and the filtered total count.
///
/// Account-owned filters, search and order (id, username, email, status, created
/// at) go through Forge's [`AccountStore`]; profile-owned sorts (role, storage,
/// updated at) page `account_profiles` filtered by Forge's `AccountFilter`
/// subquery and hydrate the account fields with [`AccountStore::find_many_in`].
pub async fn find_cursor(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    filters: &AdminUserListFilters<'_>,
) -> Result<CursorPage<user::Model, StringIdCursor>> {
    let search = match cursor_search(filters.keyword) {
        Ok(search) => search,
        Err(_) => return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None)),
    };
    let filter = AccountFilter {
        status: filters.status.map(account_status_of),
        standing: filters.standing.map(account_standing),
        search,
    };

    if let Some(key) = account_sort_key_of(filters.sort_by) {
        return find_cursor_account_sorted(db, accounts, limit, cursor, filters, key, filter).await;
    }
    find_cursor_profile_sorted(db, accounts, limit, cursor, filters, filter).await
}

async fn find_cursor_account_sorted(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    filters: &AdminUserListFilters<'_>,
    key: AccountSortKey,
    filter: AccountFilter,
) -> Result<CursorPage<user::Model, StringIdCursor>> {
    let role = filters.role;
    let scope = || {
        role.map(|role| {
            AccountScope::ids(
                account_profile::Entity::find()
                    .select_only()
                    .column(account_profile::Column::Id)
                    .filter(account_profile::Column::Role.eq(role)),
                account_profile::Column::Id,
            )
        })
    };
    let order = AccountOrder {
        key,
        direction: filters.sort_order,
    };
    let decoded = cursor
        .as_ref()
        .map(|(value, id)| decode_account_cursor(value, *id, filters.sort_by, filters.sort_order))
        .transpose()?;
    let total = accounts
        .count_in(db, &filter, scope())
        .await
        .map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let page = accounts
        .page_in(
            db,
            AccountPageQuery {
                filter: &filter,
                scope: scope(),
                order,
                limit,
                cursor: decoded.as_ref(),
            },
        )
        .await
        .map_err(AsterError::from)?;
    let ids: Vec<i64> = page
        .items
        .iter()
        .map(|account| account.id().get())
        .collect();
    let profiles = account_profile_repo::find_by_ids(db, &ids).await?;
    let items: Vec<user::Model> = page
        .items
        .iter()
        .map(|account| {
            let id = account.id().get();
            user_from_account(account, profiles.get(&id))
        })
        .collect();
    let next_cursor = page.next_cursor.as_ref().map(encode_account_cursor);
    Ok(CursorPage::new(items, total, limit.get(), next_cursor))
}

async fn find_cursor_profile_sorted(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    filters: &AdminUserListFilters<'_>,
    filter: AccountFilter,
) -> Result<CursorPage<user::Model, StringIdCursor>> {
    let mut base =
        account_profile::Entity::find().filter(filter.restrict(account_profile::Column::Id));
    if let Some(role) = filters.role {
        base = base.filter(account_profile::Column::Role.eq(role));
    }
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = cursor {
        query = query.filter(profile_user_after(
            filters.sort_by,
            filters.sort_order,
            &value,
            id,
        )?);
    }
    let query = match filters.sort_by {
        AdminUserSortBy::Role => order_by_column_with_id(
            query,
            account_profile::Column::Role,
            filters.sort_order,
            account_profile::Column::Id,
        ),
        AdminUserSortBy::StorageUsed => order_by_column_with_id(
            query,
            account_profile::Column::StorageUsed,
            filters.sort_order,
            account_profile::Column::Id,
        ),
        AdminUserSortBy::StorageQuota => order_by_column_with_id(
            query,
            account_profile::Column::StorageQuota,
            filters.sort_order,
            account_profile::Column::Id,
        ),
        AdminUserSortBy::UpdatedAt => order_by_column_with_id(
            query,
            account_profile::Column::UpdatedAt,
            filters.sort_order,
            account_profile::Column::Id,
        ),
        AdminUserSortBy::Id
        | AdminUserSortBy::Username
        | AdminUserSortBy::Email
        | AdminUserSortBy::Status
        | AdminUserSortBy::CreatedAt => {
            return Err(AsterError::validation_error(
                "account-sorted keys do not page account_profiles",
            ));
        }
    };
    let rows = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let ids: Vec<AccountId> = rows
        .iter()
        .map(|profile| AccountId::new(profile.id))
        .collect();
    let account_read = accounts
        .find_many_in(db, &ids)
        .await
        .map_err(AsterError::from)?;
    let mut accounts_by_id: HashMap<i64, Account> = account_read
        .items
        .into_iter()
        .map(|account| (account.id().get(), account))
        .collect();
    let items: Vec<user::Model> = rows
        .into_iter()
        .filter_map(|profile| {
            let account = accounts_by_id.remove(&profile.id)?;
            Some(user_from_account(&account, Some(&profile)))
        })
        .collect();
    Ok(CursorPage::from_overfetch(items, total, limit, |model| {
        StringIdCursor {
            value: admin_user_cursor_value(model, filters.sort_by),
            id: model.id,
        }
    }))
}

/// Counts live accounts with the given Forge account status.
pub async fn count_by_status(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    status: UserStatus,
) -> Result<u64> {
    let filter = AccountFilter {
        status: Some(account_status_of(status)),
        standing: None,
        search: None,
    };
    accounts
        .count_in(db, &filter, None)
        .await
        .map_err(AsterError::from)
}

fn profile_user_after(
    sort_by: AdminUserSortBy,
    order: SortOrder,
    value: &str,
    id: i64,
) -> Result<sea_orm::Condition> {
    Ok(match sort_by {
        AdminUserSortBy::Role => after_value(
            account_profile::Column::Role,
            account_profile::Column::Id,
            decode_cursor_value::<UserRole>(value, "admin user")?,
            id,
            order,
        ),
        AdminUserSortBy::StorageUsed => after_value(
            account_profile::Column::StorageUsed,
            account_profile::Column::Id,
            decode_cursor_value::<i64>(value, "admin user")?,
            id,
            order,
        ),
        AdminUserSortBy::StorageQuota => after_value(
            account_profile::Column::StorageQuota,
            account_profile::Column::Id,
            decode_cursor_value::<i64>(value, "admin user")?,
            id,
            order,
        ),
        AdminUserSortBy::UpdatedAt => after_value(
            account_profile::Column::UpdatedAt,
            account_profile::Column::Id,
            decode_cursor_value::<DateTime<Utc>>(value, "admin user")?,
            id,
            order,
        ),
        AdminUserSortBy::Id
        | AdminUserSortBy::Username
        | AdminUserSortBy::Email
        | AdminUserSortBy::Status
        | AdminUserSortBy::CreatedAt => {
            return Err(AsterError::validation_error(
                "account-sorted keys do not page account_profiles",
            ));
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

/// Locks the product profile row of a live account inside the caller's write transaction.
/// Product quota and lock flows use this row lock in place of the legacy user-row lock.
pub async fn lock_profile_by_id<C: InTransaction>(db: &C, id: i64) -> Result<()> {
    account_profile_repo::lock_by_id(db, id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))?;
    Ok(())
}

/// Fetches the product profile row of a live account, or `RecordNotFound`.
pub async fn find_profile_by_id<C: ConnectionTrait>(
    db: &C,
    id: i64,
) -> Result<account_profile::Model> {
    account_profile_repo::find_by_id(db, id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))
}

/// Lists every live account with its profile, ordered by account id ascending.
pub async fn find_all<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
) -> Result<Vec<user::Model>> {
    let profiles = account_profile::Entity::find()
        .filter(AccountFilter::default().restrict(account_profile::Column::Id))
        .order_by_asc(account_profile::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let ids: Vec<AccountId> = profiles.iter().map(|p| AccountId::new(p.id)).collect();
    let read = accounts
        .find_many_in(db, &ids)
        .await
        .map_err(AsterError::from)?;
    let profiles: HashMap<i64, account_profile::Model> = profiles
        .into_iter()
        .map(|profile| (profile.id, profile))
        .collect();
    let mut items = read
        .items
        .iter()
        .map(|account| {
            let id = account.id().get();
            user_from_account(account, profiles.get(&id))
        })
        .collect::<Vec<_>>();
    items.sort_by_key(|user| user.id);
    Ok(items)
}

/// Finds a live Forge account and its Drive user projection by id.
///
/// Errors with `RecordNotFound` when the account does not exist.
pub(crate) async fn find_with_account<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    id: i64,
) -> Result<(Account, user::Model)> {
    let account = accounts
        .find_in(db, AccountId::new(id))
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))?;
    let profile = account_profile_repo::find_by_id(db, id).await?;
    let user = user_from_account(&account, profile.as_ref());
    Ok((account, user))
}

/// Finds a user by id through Forge's account table and its product profile.
///
/// Errors with `RecordNotFound` when the account does not exist.
pub async fn find_by_id<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    id: i64,
) -> Result<user::Model> {
    Ok(find_with_account(db, accounts, id).await?.1)
}

/// Lists the users with the given ids through Forge's account table; unknown ids are simply
/// absent from the result.
pub async fn find_by_ids<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    ids: &[i64],
) -> Result<Vec<user::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let account_ids: Vec<AccountId> = ids.iter().copied().map(AccountId::new).collect();
    let read = accounts
        .find_many_in(db, &account_ids)
        .await
        .map_err(AsterError::from)?;
    let profiles = account_profile_repo::find_by_ids(db, ids).await?;
    Ok(read
        .items
        .iter()
        .map(|account| {
            let id = account.id().get();
            user_from_account(account, profiles.get(&id))
        })
        .collect())
}

/// The username of `id` from Forge's account table.
pub async fn find_username<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    id: i64,
) -> Result<String> {
    let account = accounts
        .find_in(db, AccountId::new(id))
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{id}")))?;
    Ok(account.username().to_owned())
}

/// Whether Forge's live account `id` is active (the equality uses Forge's account filter
/// subquery on `account_profiles`, never product-authored SQL over the Forge table).
pub async fn is_active<C: ConnectionTrait>(db: &C, id: i64) -> Result<bool> {
    let filter = AccountFilter {
        status: Some(AccountStatus::Active),
        standing: None,
        search: None,
    };
    let row = account_profile::Entity::find_by_id(id)
        .filter(filter.restrict(account_profile::Column::Id))
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(row.is_some())
}

/// The role of a live active account, or `None` when the account is absent or disabled.
pub async fn active_role<C: ConnectionTrait>(db: &C, id: i64) -> Result<Option<UserRole>> {
    let filter = AccountFilter {
        status: Some(AccountStatus::Active),
        standing: None,
        search: None,
    };
    let row = account_profile::Entity::find_by_id(id)
        .filter(filter.restrict(account_profile::Column::Id))
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(row.map(|profile| profile.role))
}

/// Finds a user by exact username through Forge's login lookup.
pub async fn find_by_username<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    username: &str,
) -> Result<Option<user::Model>> {
    let Ok(identifier) = aster_forge_validation::identity::login::LoginIdentifier::parse(
        username,
        &crate::services::auth::kernel::USERNAME_POLICY,
    ) else {
        return Ok(None);
    };
    let Some(login) = accounts
        .find_login_in(db, &identifier)
        .await
        .map_err(AsterError::from)?
    else {
        return Ok(None);
    };
    let account = login.account();
    let profile = account_profile_repo::find_by_id(db, account.id().get()).await?;
    Ok(Some(user_from_account(account, profile.as_ref())))
}

/// Finds a user by exact email address through Forge's login lookup.
pub async fn find_by_email<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    email: &str,
) -> Result<Option<user::Model>> {
    let normalized =
        aster_forge_validation::email::NormalizedEmail::parse(email).map_err(AsterError::from)?;
    let identifier = aster_forge_validation::identity::login::LoginIdentifier::Email(normalized);
    let Some(login) = accounts
        .find_login_in(db, &identifier)
        .await
        .map_err(AsterError::from)?
    else {
        return Ok(None);
    };
    let account = login.account();
    let profile = account_profile_repo::find_by_id(db, account.id().get()).await?;
    Ok(Some(user_from_account(account, profile.as_ref())))
}

/// Finds a live account by username or email for product selects (team member targets).
pub async fn find_by_username_or_email<C: ConnectionTrait>(
    db: &C,
    accounts: &AccountStore,
    identifier: &str,
) -> Result<Option<user::Model>> {
    let Ok(parsed) = aster_forge_validation::identity::login::LoginIdentifier::parse(
        identifier,
        &crate::services::auth::kernel::USERNAME_POLICY,
    ) else {
        return Ok(None);
    };
    let Some(login) = accounts
        .find_login_in(db, &parsed)
        .await
        .map_err(AsterError::from)?
    else {
        return Ok(None);
    };
    let account = login.account();
    let profile = account_profile_repo::find_by_id(db, account.id().get()).await?;
    Ok(Some(user_from_account(account, profile.as_ref())))
}

/// Public identity display names for a batch of ids: `account_profiles.display_name`
/// when set, else the username read from Forge's account store. Missing and
/// deleted accounts are absent from the map.
pub async fn find_public_display_names(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    ids: &[i64],
) -> Result<HashMap<i64, String>> {
    let ids: Vec<i64> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let profiles = account_profile_repo::find_by_ids(db, &ids).await?;
    let account_ids: Vec<AccountId> = ids.iter().copied().map(AccountId::new).collect();
    let read = accounts
        .find_many_in(db, &account_ids)
        .await
        .map_err(AsterError::from)?;
    let mut names = HashMap::with_capacity(read.items.len());
    for account in read.items {
        let id = account.id().get();
        let display_name = profiles
            .get(&id)
            .and_then(|profile| profile.display_name.as_deref())
            .filter(|name| !name.trim().is_empty());
        names.insert(
            id,
            display_name.map_or_else(|| account.username().to_owned(), str::to_owned),
        );
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_cursor_roundtrip_for_forge_sorted_keys() {
        let created_at = DateTime::parse_from_rfc3339("2026-12-27T01:02:03Z")
            .unwrap()
            .with_timezone(&Utc);
        for (sort_by, value) in [
            (AdminUserSortBy::Id, AccountSortValue::Id),
            (
                AdminUserSortBy::Username,
                AccountSortValue::Username("alice".to_string()),
            ),
            (
                AdminUserSortBy::Email,
                AccountSortValue::Email(Some("alice@example.com".to_string())),
            ),
            (
                AdminUserSortBy::Status,
                AccountSortValue::Status("active".to_string()),
            ),
            (
                AdminUserSortBy::CreatedAt,
                AccountSortValue::CreatedAt(created_at),
            ),
        ] {
            let cursor = AccountCursor {
                direction: SortOrder::Asc,
                value,
                id: AccountId::new(42),
            };
            let encoded = encode_account_cursor(&cursor);
            assert_eq!(encoded.id, 42);
            let decoded =
                decode_account_cursor(&encoded.value, encoded.id, sort_by, SortOrder::Asc)
                    .expect("encoded cursor should decode");
            assert_eq!(decoded, cursor, "{sort_by:?}");
        }
    }

    #[test]
    fn account_cursor_decodes_disabled_status_and_rejects_bad_json() {
        let decoded =
            decode_account_cursor(r#""disabled""#, 7, AdminUserSortBy::Status, SortOrder::Desc)
                .expect("disabled status should decode");
        assert_eq!(
            decoded.value,
            AccountSortValue::Status("disabled".to_string())
        );
        assert!(
            decode_account_cursor("not-json", 7, AdminUserSortBy::Username, SortOrder::Asc)
                .is_err()
        );
    }

    #[test]
    fn account_sort_key_maps_only_forge_orders() {
        for key in [
            AdminUserSortBy::Id,
            AdminUserSortBy::Username,
            AdminUserSortBy::Email,
            AdminUserSortBy::Status,
            AdminUserSortBy::CreatedAt,
        ] {
            assert!(account_sort_key_of(key).is_some(), "{key:?}");
        }
        for key in [
            AdminUserSortBy::Role,
            AdminUserSortBy::StorageUsed,
            AdminUserSortBy::StorageQuota,
            AdminUserSortBy::UpdatedAt,
        ] {
            assert!(account_sort_key_of(key).is_none(), "{key:?}");
        }
    }

    #[test]
    fn user_status_and_account_status_roundtrip() {
        for status in [UserStatus::Active, UserStatus::Disabled] {
            assert_eq!(user_status_of(account_status_of(status)), status);
        }
    }

    #[test]
    fn cursor_search_trims_empty_and_refuses_oversized_keywords() {
        assert!(cursor_search(None).unwrap().is_none());
        assert!(cursor_search(Some("  ")).unwrap().is_none());
        assert!(cursor_search(Some("alice")).unwrap().is_some());
        let oversized = "a".repeat(255);
        assert!(cursor_search(Some(&oversized)).is_err());
    }
}
