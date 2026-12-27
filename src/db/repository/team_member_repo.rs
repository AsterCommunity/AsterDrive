//! 仓储模块：`team_member_repo`。

use crate::api::pagination::AdminTeamMemberSortBy;
use crate::db::repository::cursor;
use crate::db::repository::team_repo::team_keyword_condition;
use crate::db::repository::{account_profile_repo, user_repo};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::{
    team,
    team_member::{self, Entity as TeamMember},
    user,
};
use aster_drive_model::types::{TeamMemberRole, UserStatus};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::{
    Account, AccountCursor, AccountFilter, AccountOrder, AccountPageQuery, AccountScope,
    AccountSortKey, AccountSortValue, AccountStore,
};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::numbers::i64_to_u64;
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    ExprTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::{Expr, Order},
};
use std::collections::HashMap;

/// Authorization snapshot of a user's membership in a non-archived team.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct ActiveTeamAccessSnapshot {
    /// Id of the team the user has access to.
    pub team_id: i64,
    /// Policy group applied to the team, when configured.
    pub policy_group_id: Option<i64>,
    /// The user's role within the team.
    pub role: TeamMemberRole,
}

/// Filters and ordering for the admin team member page listing.
#[derive(Debug, Clone, Copy)]
pub struct TeamMemberPageFilters<'a> {
    /// Restricts results to this team role.
    pub role: Option<TeamMemberRole>,
    /// Restricts results to users with this account status.
    pub status: Option<UserStatus>,
    /// Keyword matched by Forge's account search against username or email.
    pub keyword: Option<&'a str>,
    /// Result ordering key.
    pub sort_by: AdminTeamMemberSortBy,
    /// Result ordering direction.
    pub sort_order: SortOrder,
}

/// Ordering override for user team memberships; defaults to `updated_at` descending when unset.
pub type UserTeamMembershipOrder = (team_member::Column, SortOrder);

fn team_member_role_rank_expr() -> sea_orm::sea_query::SimpleExpr {
    Expr::case(
        Expr::col((team_member::Entity, team_member::Column::Role)).eq(TeamMemberRole::Owner),
        0i32,
    )
    .case(
        Expr::col((team_member::Entity, team_member::Column::Role)).eq(TeamMemberRole::Admin),
        1i32,
    )
    .finally(2i32)
    .into()
}

/// Inserts a new team membership row.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: team_member::ActiveModel,
) -> Result<team_member::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Updates an existing team membership row.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: team_member::ActiveModel,
) -> Result<team_member::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Deletes a team membership row by id.
///
/// Errors with `RecordNotFound` when no row with the id exists.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = TeamMember::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("team_member #{id}")));
    }
    Ok(())
}

/// Finds a user's membership row in a team.
pub async fn find_by_team_and_user<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    user_id: i64,
) -> Result<Option<team_member::Model>> {
    TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.eq(user_id))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Returns the user's authorization snapshot in a team, ignoring archived teams.
///
/// Joins the team row so the policy group is resolved in the same query.
pub async fn find_active_team_access<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    user_id: i64,
) -> Result<Option<ActiveTeamAccessSnapshot>> {
    TeamMember::find()
        .select_only()
        .column_as(Expr::col((team::Entity, team::Column::Id)), "team_id")
        .column_as(
            Expr::col((team::Entity, team::Column::PolicyGroupId)),
            "policy_group_id",
        )
        .column_as(
            Expr::col((team_member::Entity, team_member::Column::Role)),
            "role",
        )
        .inner_join(team::Entity)
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.eq(user_id))
        .filter(team::Column::ArchivedAt.is_null())
        .into_model::<ActiveTeamAccessSnapshot>()
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Locking authorization read sees current membership under MySQL REPEATABLE READ.
/// The caller also serializes membership changes through the team's owner row.
pub(crate) async fn lock_by_team_and_user<C: InTransaction>(
    db: &C,
    team_id: i64,
    user_id: i64,
) -> Result<Option<team_member::Model>> {
    Ok(TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.eq(user_id))
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Lists the user's memberships in non-archived teams together with the team rows.
pub async fn list_by_user_with_team(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_team_for_archived_state(db, user_id, false, None, None).await
}

/// Lists the user's memberships in archived teams together with the team rows.
pub async fn list_by_user_with_archived_team(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_team_for_archived_state(db, user_id, true, None, None).await
}

/// Returns one keyset page of the user's non-archived team memberships, ordered by
/// the requested membership column (default `updated_at` descending) and team id.
pub async fn list_by_user_with_team_cursor(
    db: &DatabaseConnection,
    user_id: i64,
    keyword: Option<&str>,
    limit: PageLimit,
    after: Option<(String, i64)>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<CursorPage<(team_member::Model, team::Model), StringIdCursor>> {
    list_by_user_with_team_cursor_for_archived_state(
        db, user_id, false, keyword, limit, after, order,
    )
    .await
}

/// Returns one keyset page of the user's archived team memberships.
pub async fn list_by_user_with_archived_team_cursor(
    db: &DatabaseConnection,
    user_id: i64,
    keyword: Option<&str>,
    limit: PageLimit,
    after: Option<(String, i64)>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<CursorPage<(team_member::Model, team::Model), StringIdCursor>> {
    list_by_user_with_team_cursor_for_archived_state(
        db, user_id, true, keyword, limit, after, order,
    )
    .await
}

async fn list_by_user_with_team_cursor_for_archived_state(
    db: &DatabaseConnection,
    user_id: i64,
    archived: bool,
    keyword: Option<&str>,
    limit: PageLimit,
    after: Option<(String, i64)>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<CursorPage<(team_member::Model, team::Model), StringIdCursor>> {
    let backend = db.get_database_backend();
    let base = {
        let mut query = TeamMember::find()
            .inner_join(team::Entity)
            .select_also(team::Entity)
            .filter(team_member::Column::UserId.eq(user_id));
        query = if archived {
            query.filter(team::Column::ArchivedAt.is_not_null())
        } else {
            query.filter(team::Column::ArchivedAt.is_null())
        };
        if let Some(keyword) = keyword.map(str::trim).filter(|keyword| !keyword.is_empty()) {
            query = query.filter(team_keyword_condition(backend, keyword));
        }
        query
    };
    let (order_column, order_direction) =
        order.unwrap_or((team_member::Column::UpdatedAt, SortOrder::Desc));
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = after {
        query = query.filter(team_membership_cursor_condition(
            &value,
            id,
            order_column,
            order_direction,
        )?);
    }
    let rows = order_by_column_with_id(query, order_column, order_direction, team::Column::Id)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let items = rows
        .into_iter()
        .filter_map(|(membership, team)| team.map(|team| (membership, team)))
        .collect();
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |(membership, team)| StringIdCursor {
            value: team_membership_cursor_value(membership, order_column),
            id: team.id,
        },
    ))
}

fn team_membership_cursor_value(
    membership: &team_member::Model,
    order_column: team_member::Column,
) -> String {
    match order_column {
        team_member::Column::Id => cursor::encode_cursor_value(&membership.id),
        team_member::Column::TeamId => cursor::encode_cursor_value(&membership.team_id),
        team_member::Column::UserId => cursor::encode_cursor_value(&membership.user_id),
        team_member::Column::Role => cursor::encode_cursor_value(&membership.role),
        team_member::Column::CreatedAt => cursor::encode_cursor_value(&membership.created_at),
        team_member::Column::UpdatedAt => cursor::encode_cursor_value(&membership.updated_at),
    }
}

fn team_membership_cursor_condition(
    value: &str,
    id: i64,
    order_column: team_member::Column,
    sort_order: SortOrder,
) -> Result<Condition> {
    Ok(match order_column {
        team_member::Column::Id => cursor::after_value(
            team_member::Column::Id,
            team::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "team")?,
            id,
            sort_order,
        ),
        team_member::Column::TeamId => cursor::after_value(
            team_member::Column::TeamId,
            team::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "team")?,
            id,
            sort_order,
        ),
        team_member::Column::UserId => cursor::after_value(
            team_member::Column::UserId,
            team::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "team")?,
            id,
            sort_order,
        ),
        team_member::Column::Role => cursor::after_value(
            team_member::Column::Role,
            team::Column::Id,
            cursor::decode_cursor_value::<TeamMemberRole>(value, "team")?,
            id,
            sort_order,
        ),
        team_member::Column::CreatedAt => cursor::after_value(
            team_member::Column::CreatedAt,
            team::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team")?,
            id,
            sort_order,
        ),
        team_member::Column::UpdatedAt => cursor::after_value(
            team_member::Column::UpdatedAt,
            team::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team")?,
            id,
            sort_order,
        ),
    })
}

async fn list_by_user_with_team_for_archived_state(
    db: &DatabaseConnection,
    user_id: i64,
    archived: bool,
    keyword: Option<&str>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    let backend = db.get_database_backend();
    let mut query = TeamMember::find()
        .inner_join(team::Entity)
        .select_also(team::Entity)
        .filter(team_member::Column::UserId.eq(user_id));

    let (order_column, order_direction) =
        order.unwrap_or((team_member::Column::UpdatedAt, SortOrder::Desc));
    query = order_by_column_with_id(query, order_column, order_direction, team::Column::Id);

    query = if archived {
        query.filter(team::Column::ArchivedAt.is_not_null())
    } else {
        query.filter(team::Column::ArchivedAt.is_null())
    };

    if let Some(keyword) = keyword.map(str::trim).filter(|keyword| !keyword.is_empty()) {
        query = query.filter(team_keyword_condition(backend, keyword));
    }

    Ok(query
        .all(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .filter_map(|(membership, team)| team.map(|team| (membership, team)))
        .collect())
}

fn account_status_of(status: UserStatus) -> aster_forge_auth::accounts::AccountStatus {
    user_repo::account_status_of(status)
}

fn team_member_account_sort_key(sort_by: AdminTeamMemberSortBy) -> Option<AccountSortKey> {
    match sort_by {
        AdminTeamMemberSortBy::Username => Some(AccountSortKey::Username),
        AdminTeamMemberSortBy::Email => Some(AccountSortKey::Email),
        AdminTeamMemberSortBy::Status => Some(AccountSortKey::Status),
        AdminTeamMemberSortBy::Role
        | AdminTeamMemberSortBy::CreatedAt
        | AdminTeamMemberSortBy::UpdatedAt => None,
    }
}

/// Decodes a member page cursor for the account-ordered sorts.
fn decode_member_account_cursor(
    value: &str,
    id: i64,
    sort_by: AdminTeamMemberSortBy,
    direction: SortOrder,
) -> Result<AccountCursor> {
    let sort_value = match sort_by {
        AdminTeamMemberSortBy::Username => {
            AccountSortValue::Username(cursor::decode_cursor_value::<String>(value, "team member")?)
        }
        AdminTeamMemberSortBy::Email => AccountSortValue::Email(Some(
            cursor::decode_cursor_value::<String>(value, "team member")?,
        )),
        AdminTeamMemberSortBy::Status => {
            let status = cursor::decode_cursor_value::<UserStatus>(value, "team member")?;
            let stored = match status {
                UserStatus::Active => "active",
                UserStatus::Disabled => "disabled",
            };
            AccountSortValue::Status(stored.to_owned())
        }
        _ => {
            return Err(AsterError::validation_error(
                "team member cursor sort is not account-ordered",
            ));
        }
    };
    Ok(AccountCursor {
        direction,
        value: sort_value,
        id: AccountId::new(id),
    })
}

fn encode_member_account_cursor(cursor: &AccountCursor) -> StringIdCursor {
    let value = match &cursor.value {
        AccountSortValue::Username(username) => cursor::encode_cursor_value(username),
        AccountSortValue::Email(email) => cursor::encode_cursor_value(email),
        AccountSortValue::Status(status) => cursor::encode_cursor_value(status),
        _ => cursor::encode_cursor_value(&cursor.id.get()),
    };
    StringIdCursor {
        value,
        id: cursor.id.get(),
    }
}

async fn hydrate_team_members(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    rows: Vec<team_member::Model>,
) -> Result<Vec<(team_member::Model, user::Model)>> {
    let user_ids: Vec<i64> = rows.iter().map(|row| row.user_id).collect();
    let account_ids: Vec<AccountId> = user_ids.iter().copied().map(AccountId::new).collect();
    let read = accounts
        .find_many_in(db, &account_ids)
        .await
        .map_err(AsterError::from)?;
    let profiles = account_profile_repo::find_by_ids(db, &user_ids).await?;
    let mut accounts_by_id: HashMap<i64, Account> = read
        .items
        .into_iter()
        .map(|account| (account.id().get(), account))
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|membership| {
            let account = accounts_by_id.remove(&membership.user_id)?;
            let user = user_repo::user_from_account(&account, profiles.get(&membership.user_id));
            Some((membership, user))
        })
        .collect())
}

/// Lists a team's memberships together with the member users, oldest membership first.
pub async fn list_by_team_with_user(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    team_id: i64,
) -> Result<Vec<(team_member::Model, user::Model)>> {
    let memberships = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .order_by_asc(team_member::Column::CreatedAt)
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if memberships.is_empty() {
        return Ok(vec![]);
    }
    hydrate_team_members(db, accounts, memberships).await
}

/// Returns one admin keyset page of a team's memberships with member users, the
/// filtered total and the next `(sort value, id)` cursor.
///
/// Account-ordered sorts (username, email, status) page through Forge's
/// [`AccountStore`] with the team's memberships as the scope; product-ordered
/// sorts (role, joined/updated time) page `team_members` and filter account
/// conditions through Forge's `AccountFilter::restrict` subquery.
pub async fn list_page_by_team_with_user(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    team_id: i64,
    limit: PageLimit,
    after: Option<(String, i64)>,
    filters: &TeamMemberPageFilters<'_>,
) -> Result<CursorPage<(team_member::Model, user::Model), StringIdCursor>> {
    let search = user_repo::cursor_search(filters.keyword)?;
    let filter = AccountFilter {
        status: filters.status.map(account_status_of),
        standing: None,
        search,
    };
    if let Some(key) = team_member_account_sort_key(filters.sort_by) {
        return list_team_page_by_account_sort(db, accounts, team_id, limit, after, filters, key)
            .await;
    }
    list_team_page_by_product_sort(db, accounts, team_id, limit, after, filters, filter).await
}

async fn list_team_page_by_account_sort(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    team_id: i64,
    limit: PageLimit,
    after: Option<(String, i64)>,
    filters: &TeamMemberPageFilters<'_>,
    key: AccountSortKey,
) -> Result<CursorPage<(team_member::Model, user::Model), StringIdCursor>> {
    let search = user_repo::cursor_search(filters.keyword)?;
    let filter = AccountFilter {
        status: filters.status.map(account_status_of),
        standing: None,
        search,
    };
    let role = filters.role;
    let scope = || {
        let mut select = TeamMember::find()
            .select_only()
            .column(team_member::Column::UserId)
            .filter(team_member::Column::TeamId.eq(team_id));
        if let Some(role) = role {
            select = select.filter(team_member::Column::Role.eq(role));
        }
        AccountScope::ids(select, team_member::Column::UserId)
    };
    let order = AccountOrder {
        key,
        direction: filters.sort_order,
    };
    let decoded = after
        .as_ref()
        .map(|(value, id)| {
            decode_member_account_cursor(value, *id, filters.sort_by, filters.sort_order)
        })
        .transpose()?;
    let total = accounts
        .count_in(db, &filter, Some(scope()))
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
                scope: Some(scope()),
                order,
                limit,
                cursor: decoded.as_ref(),
            },
        )
        .await
        .map_err(AsterError::from)?;
    let page_ids: Vec<i64> = page
        .items
        .iter()
        .map(|account| account.id().get())
        .collect();
    let mut memberships = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.is_in(page_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    if let Some(role) = filters.role {
        memberships.retain(|membership| membership.role == role);
    }
    let mut membership_by_user: HashMap<i64, team_member::Model> = memberships
        .into_iter()
        .map(|membership| (membership.user_id, membership))
        .collect();
    let profiles = account_profile_repo::find_by_ids(db, &page_ids).await?;
    let items: Vec<(team_member::Model, user::Model)> = page
        .items
        .iter()
        .filter_map(|account| {
            let id = account.id().get();
            let membership = membership_by_user.remove(&id)?;
            let user = user_repo::user_from_account(account, profiles.get(&id));
            Some((membership, user))
        })
        .collect();
    let next_cursor = page.next_cursor.as_ref().map(encode_member_account_cursor);
    Ok(CursorPage::new(items, total, limit.get(), next_cursor))
}

async fn list_team_page_by_product_sort(
    db: &DatabaseConnection,
    accounts: &AccountStore,
    team_id: i64,
    limit: PageLimit,
    after: Option<(String, i64)>,
    filters: &TeamMemberPageFilters<'_>,
    filter: AccountFilter,
) -> Result<CursorPage<(team_member::Model, user::Model), StringIdCursor>> {
    let mut base = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(filter.restrict(team_member::Column::UserId));
    if let Some(role) = filters.role {
        base = base.filter(team_member::Column::Role.eq(role));
    }
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = after {
        query = query.filter(team_member_product_cursor_condition(
            &value,
            id,
            filters.sort_by,
            filters.sort_order,
        )?);
    }
    let query = match filters.sort_by {
        AdminTeamMemberSortBy::Role => {
            let ordered = match filters.sort_order {
                SortOrder::Asc => query.order_by(team_member_role_rank_expr(), Order::Asc),
                SortOrder::Desc => query.order_by(team_member_role_rank_expr(), Order::Desc),
            };
            order_by_column(ordered, team_member::Column::UserId, filters.sort_order)
        }
        AdminTeamMemberSortBy::CreatedAt => order_by_column_with_id(
            query,
            team_member::Column::CreatedAt,
            filters.sort_order,
            team_member::Column::UserId,
        ),
        AdminTeamMemberSortBy::UpdatedAt => order_by_column_with_id(
            query,
            team_member::Column::UpdatedAt,
            filters.sort_order,
            team_member::Column::UserId,
        ),
        _ => {
            return Err(AsterError::validation_error(
                "account-ordered team member sorts do not page team_members",
            ));
        }
    };
    let rows = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let items = hydrate_team_members(db, accounts, rows).await?;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |(membership, user)| StringIdCursor {
            value: team_member_page_cursor_value(membership, user, filters.sort_by),
            id: user.id,
        },
    ))
}

fn team_member_page_cursor_value(
    membership: &team_member::Model,
    _user: &user::Model,
    sort_by: AdminTeamMemberSortBy,
) -> String {
    match sort_by {
        AdminTeamMemberSortBy::Role => cursor::encode_cursor_value(&membership.role),
        AdminTeamMemberSortBy::CreatedAt => cursor::encode_cursor_value(&membership.created_at),
        AdminTeamMemberSortBy::UpdatedAt => cursor::encode_cursor_value(&membership.updated_at),
        AdminTeamMemberSortBy::Username
        | AdminTeamMemberSortBy::Email
        | AdminTeamMemberSortBy::Status => String::new(),
    }
}

fn team_member_product_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminTeamMemberSortBy,
    sort_order: SortOrder,
) -> Result<Condition> {
    Ok(match sort_by {
        AdminTeamMemberSortBy::CreatedAt => cursor::after_value(
            team_member::Column::CreatedAt,
            team_member::Column::UserId,
            cursor::decode_cursor_value::<DateTime<Utc>>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::UpdatedAt => cursor::after_value(
            team_member::Column::UpdatedAt,
            team_member::Column::UserId,
            cursor::decode_cursor_value::<DateTime<Utc>>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::Role => {
            let role = cursor::decode_cursor_value::<TeamMemberRole>(value, "team member")?;
            let rank = |role: TeamMemberRole| match role {
                TeamMemberRole::Owner => 0_u8,
                TeamMemberRole::Admin => 1_u8,
                TeamMemberRole::Member => 2_u8,
            };
            let roles = [
                TeamMemberRole::Owner,
                TeamMemberRole::Admin,
                TeamMemberRole::Member,
            ];
            let cursor_rank = rank(role);
            let (roles_after, id_condition): (Vec<TeamMemberRole>, Condition) = match sort_order {
                SortOrder::Asc => (
                    roles
                        .into_iter()
                        .filter(|candidate| rank(*candidate) > cursor_rank)
                        .collect(),
                    Condition::all().add(team_member::Column::UserId.gt(id)),
                ),
                SortOrder::Desc => (
                    roles
                        .into_iter()
                        .filter(|candidate| rank(*candidate) < cursor_rank)
                        .collect(),
                    Condition::all().add(team_member::Column::UserId.lt(id)),
                ),
            };
            let same_role = Condition::all()
                .add(team_member::Column::Role.eq(role))
                .add(id_condition);
            if roles_after.is_empty() {
                same_role
            } else {
                Condition::any()
                    .add(team_member::Column::Role.is_in(roles_after))
                    .add(same_role)
            }
        }
        AdminTeamMemberSortBy::Username
        | AdminTeamMemberSortBy::Email
        | AdminTeamMemberSortBy::Status => {
            return Err(AsterError::validation_error(
                "team member cursor sort is not product-ordered",
            ));
        }
    })
}

/// Counts a team's memberships.
pub async fn count_by_team(db: &DatabaseConnection, team_id: i64) -> Result<u64> {
    let count = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .count(db)
        .await
        .map_err(AsterError::from)?;
    Ok(count)
}

/// Counts members for each of the given teams; teams without members are absent from the map.
pub async fn count_by_team_ids(
    db: &DatabaseConnection,
    team_ids: &[i64],
) -> Result<HashMap<i64, u64>> {
    if team_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let counts = TeamMember::find()
        .select_only()
        .column(team_member::Column::TeamId)
        .column_as(
            Expr::col((team_member::Entity, team_member::Column::Id)).count(),
            "member_count",
        )
        .filter(team_member::Column::TeamId.is_in(team_ids.iter().copied()))
        .group_by(team_member::Column::TeamId)
        .into_tuple::<(i64, i64)>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    counts
        .into_iter()
        .map(|(team_id, member_count)| {
            Ok((team_id, i64_to_u64(member_count, "team member count")?))
        })
        .collect()
}

/// Counts a team's members holding the given role.
pub async fn count_by_team_and_role<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    role: TeamMemberRole,
) -> Result<u64> {
    let count = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::Role.eq(role))
        .count(db)
        .await
        .map_err(AsterError::from)?;
    Ok(count)
}

/// Counts a team's members grouped by role; roles without members are absent from the result.
pub async fn count_by_team_grouped_by_role(
    db: &DatabaseConnection,
    team_id: i64,
) -> Result<Vec<(TeamMemberRole, u64)>> {
    let counts = TeamMember::find()
        .select_only()
        .column(team_member::Column::Role)
        .column_as(
            Expr::col((team_member::Entity, team_member::Column::Id)).count(),
            "member_count",
        )
        .filter(team_member::Column::TeamId.eq(team_id))
        .group_by(team_member::Column::Role)
        .into_tuple::<(TeamMemberRole, i64)>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    counts
        .into_iter()
        .map(|(role, member_count)| Ok((role, i64_to_u64(member_count, "team member count")?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_auth::accounts::AccountSearch;
    use sea_orm::{DbBackend, QueryTrait};

    #[test]
    fn product_sorted_team_page_filters_through_forge_account_subquery() {
        let filter = AccountFilter {
            status: Some(account_status_of(UserStatus::Active)),
            standing: None,
            search: AccountSearch::username_or_email("alice"),
        };
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .filter(filter.restrict(team_member::Column::UserId))
                .build(DbBackend::Sqlite)
        );
        assert!(
            sql.as_str().contains(r#""user_id" IN (SELECT"#)
                || sql
                    .as_str()
                    .contains(r#""team_members"."user_id" IN (SELECT"#),
            "{sql}"
        );
        assert!(sql.as_str().contains("aster_forge_auth_accounts"), "{sql}");
        assert!(!sql.as_str().contains("users_search_fts"), "{sql}");
    }
}
