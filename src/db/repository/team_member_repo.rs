//! 仓储模块：`team_member_repo`。

use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use std::collections::HashMap;

use crate::api::pagination::AdminTeamMemberSortBy;
use crate::db::repository::cursor;
use crate::db::repository::team_repo::team_keyword_condition;
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::search_query::{
    escape_like_query, lower_like_condition, mysql_boolean_mode_query, sqlite_fts_match_condition,
    sqlite_match_query,
};
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend,
    EntityTrait, ExprTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    sea_query::{Expr, Order, extension::postgres::PgExpr},
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::{
    team,
    team_member::{self, Entity as TeamMember},
    user,
};
use aster_drive_model::types::{TeamMemberRole, UserStatus};
use aster_forge_utils::numbers::i64_to_u64;

const SQLITE_USERS_FTS_TABLE: &str = "users_search_fts";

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
    /// Keyword matched against username, email, or numeric user id.
    pub keyword: Option<&'a str>,
    /// Result ordering key.
    pub sort_by: AdminTeamMemberSortBy,
    /// Result ordering direction.
    pub sort_order: SortOrder,
}

/// Ordering override for user team memberships; defaults to `updated_at` descending when unset.
pub type UserTeamMembershipOrder = (team_member::Column, SortOrder);

fn team_member_keyword_like_condition(keyword: &str) -> Condition {
    let mut condition = Condition::any()
        .add(lower_like_condition(
            (user::Entity, user::Column::Username),
            keyword,
        ))
        .add(lower_like_condition(
            (user::Entity, user::Column::Email),
            keyword,
        ));

    if let Ok(user_id) = keyword.parse::<i64>() {
        condition = condition.add(Expr::col((user::Entity, user::Column::Id)).eq(user_id));
    }

    condition
}

fn team_member_keyword_condition(backend: DbBackend, keyword: &str) -> Condition {
    let parsed_user_id = keyword.parse::<i64>().ok();

    match backend {
        DbBackend::Postgres => {
            let pattern = format!("%{}%", escape_like_query(keyword));
            let mut condition = Condition::any()
                .add(Expr::col((user::Entity, user::Column::Username)).ilike(pattern.clone()))
                .add(Expr::col((user::Entity, user::Column::Email)).ilike(pattern));

            if let Some(user_id) = parsed_user_id {
                condition = condition.add(user::Column::Id.eq(user_id));
            }

            condition
        }
        DbBackend::MySql => mysql_boolean_mode_query(keyword)
            .map(|boolean_query| {
                let mut condition = Condition::any().add(Expr::cust_with_exprs(
                    "MATCH(?, ?) AGAINST (? IN BOOLEAN MODE)",
                    [
                        Expr::col((user::Entity, user::Column::Username)),
                        Expr::col((user::Entity, user::Column::Email)),
                        Expr::val(boolean_query),
                    ],
                ));
                if let Some(user_id) = parsed_user_id {
                    condition =
                        condition.add(Expr::col((user::Entity, user::Column::Id)).eq(user_id));
                }
                condition
            })
            .unwrap_or_else(|| team_member_keyword_like_condition(keyword)),
        DbBackend::Sqlite => sqlite_match_query(keyword)
            .map(|match_query| {
                let mut condition = Condition::any().add(sqlite_fts_match_condition(
                    (user::Entity, user::Column::Id),
                    SQLITE_USERS_FTS_TABLE,
                    &match_query,
                ));
                if let Some(user_id) = parsed_user_id {
                    condition =
                        condition.add(Expr::col((user::Entity, user::Column::Id)).eq(user_id));
                }
                condition
            })
            .unwrap_or_else(|| team_member_keyword_like_condition(keyword)),
        _ => team_member_keyword_like_condition(keyword),
    }
}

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

/// Locking authorization reads see current membership under MySQL REPEATABLE READ.
/// The caller also serializes membership changes through the team's owner row.
pub(crate) async fn find_by_team_and_user_for_authorization<C: InTransaction>(
    db: &C,
    team_id: i64,
    user_id: i64,
    for_update: bool,
) -> Result<Option<team_member::Model>> {
    let query = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.eq(user_id));
    if for_update {
        return Ok(query
            .one_for_update(db)
            .await
            .map_err(AsterError::from)?
            .into_option()
            .map(Locked::into_row));
    }
    query.one(db).await.map_err(AsterError::from)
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

/// Lists a team's memberships together with the member user rows, oldest membership first.
pub async fn list_by_team_with_user<C: ConnectionTrait>(
    db: &C,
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

    let user_ids: Vec<i64> = memberships
        .iter()
        .map(|membership| membership.user_id)
        .collect();
    let user_map: HashMap<i64, user::Model> = user::Entity::find()
        .filter(user::Column::Id.is_in(user_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .map(|user| (user.id, user))
        .collect();

    Ok(memberships
        .into_iter()
        .filter_map(|membership| {
            user_map
                .get(&membership.user_id)
                .cloned()
                .map(|user| (membership, user))
        })
        .collect())
}

/// Returns one admin keyset page of a team's memberships with user rows, the
/// filtered total and the next `(sort value, id)` cursor.
pub async fn list_page_by_team_with_user(
    db: &DatabaseConnection,
    team_id: i64,
    limit: PageLimit,
    after: Option<(String, i64)>,
    filters: &TeamMemberPageFilters<'_>,
) -> Result<CursorPage<(team_member::Model, user::Model), StringIdCursor>> {
    let backend = db.get_database_backend();
    let mut base = TeamMember::find()
        .inner_join(user::Entity)
        .select_also(user::Entity)
        .filter(team_member::Column::TeamId.eq(team_id));

    if let Some(role) = filters.role {
        base = base.filter(team_member::Column::Role.eq(role));
    }
    if let Some(status) = filters.status {
        base = base.filter(user::Column::Status.eq(status));
    }
    if let Some(keyword) = filters
        .keyword
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty())
    {
        base = base.filter(team_member_keyword_condition(backend, keyword));
    }

    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = after {
        query = query.filter(team_member_page_cursor_condition(
            &value,
            id,
            filters.sort_by,
            filters.sort_order,
        )?);
    }
    let rows = apply_admin_team_member_sort(query, filters.sort_by, filters.sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    let items = rows
        .into_iter()
        .filter_map(|(membership, user)| user.map(|user| (membership, user)))
        .collect();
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
    user: &user::Model,
    sort_by: AdminTeamMemberSortBy,
) -> String {
    match sort_by {
        AdminTeamMemberSortBy::Username => cursor::encode_cursor_value(&user.username),
        AdminTeamMemberSortBy::Email => cursor::encode_cursor_value(&user.email),
        AdminTeamMemberSortBy::Role => cursor::encode_cursor_value(&membership.role),
        AdminTeamMemberSortBy::Status => cursor::encode_cursor_value(&user.status),
        AdminTeamMemberSortBy::CreatedAt => cursor::encode_cursor_value(&membership.created_at),
        AdminTeamMemberSortBy::UpdatedAt => cursor::encode_cursor_value(&membership.updated_at),
    }
}

fn team_member_page_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminTeamMemberSortBy,
    sort_order: SortOrder,
) -> Result<Condition> {
    Ok(match sort_by {
        AdminTeamMemberSortBy::Username => cursor::after_value(
            user::Column::Username,
            user::Column::Id,
            cursor::decode_cursor_value::<String>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::Email => cursor::after_value(
            user::Column::Email,
            user::Column::Id,
            cursor::decode_cursor_value::<String>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::Status => cursor::after_value(
            user::Column::Status,
            user::Column::Id,
            cursor::decode_cursor_value::<UserStatus>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::CreatedAt => cursor::after_value(
            team_member::Column::CreatedAt,
            user::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team member")?,
            id,
            sort_order,
        ),
        AdminTeamMemberSortBy::UpdatedAt => cursor::after_value(
            team_member::Column::UpdatedAt,
            user::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team member")?,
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
                    Condition::all().add(user::Column::Id.gt(id)),
                ),
                SortOrder::Desc => (
                    roles
                        .into_iter()
                        .filter(|candidate| rank(*candidate) < cursor_rank)
                        .collect(),
                    Condition::all().add(user::Column::Id.lt(id)),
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
    })
}

fn apply_admin_team_member_sort(
    query: sea_orm::SelectTwo<team_member::Entity, user::Entity>,
    sort_by: AdminTeamMemberSortBy,
    sort_order: SortOrder,
) -> sea_orm::SelectTwo<team_member::Entity, user::Entity> {
    match sort_by {
        AdminTeamMemberSortBy::Username => {
            order_by_column_with_id(query, user::Column::Username, sort_order, user::Column::Id)
        }
        AdminTeamMemberSortBy::Email => {
            order_by_column_with_id(query, user::Column::Email, sort_order, user::Column::Id)
        }
        AdminTeamMemberSortBy::Status => {
            order_by_column_with_id(query, user::Column::Status, sort_order, user::Column::Id)
        }
        AdminTeamMemberSortBy::CreatedAt => order_by_column_with_id(
            query,
            team_member::Column::CreatedAt,
            sort_order,
            user::Column::Id,
        ),
        AdminTeamMemberSortBy::UpdatedAt => order_by_column_with_id(
            query,
            team_member::Column::UpdatedAt,
            sort_order,
            user::Column::Id,
        ),
        AdminTeamMemberSortBy::Role => {
            let ordered = match sort_order {
                SortOrder::Asc => query.order_by(team_member_role_rank_expr(), Order::Asc),
                SortOrder::Desc => query.order_by(team_member_role_rank_expr(), Order::Desc),
            };
            order_by_column(ordered, user::Column::Id, sort_order)
        }
    }
}

/// Counts a team's member rows that still join to an existing user record, keeping the
/// count aligned with `list_by_team_with_user`.
pub async fn count_by_team(db: &DatabaseConnection, team_id: i64) -> Result<u64> {
    let count = TeamMember::find()
        .select_only()
        .column_as(
            Expr::col((team_member::Entity, team_member::Column::Id)).count(),
            "member_count",
        )
        .inner_join(user::Entity)
        .filter(team_member::Column::TeamId.eq(team_id))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .unwrap_or(0);

    Ok(i64_to_u64(count, "team member count")?)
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
        .inner_join(user::Entity)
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
        .select_only()
        .column_as(
            Expr::col((team_member::Entity, team_member::Column::Id)).count(),
            "member_count",
        )
        .inner_join(user::Entity)
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::Role.eq(role))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .unwrap_or(0);

    Ok(i64_to_u64(count, "team member count")?)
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
        .inner_join(user::Entity)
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
    use sea_orm::{DbBackend, QueryTrait};

    #[test]
    fn postgres_team_member_keyword_condition_uses_ilike_and_id_match() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::Postgres, "alice"))
                .build(DbBackend::Postgres)
        );
        assert!(
            sql.as_str()
                .contains(r#""users"."username" ILIKE '%alice%'"#),
            "{sql}"
        );
        assert!(
            sql.as_str().contains(r#""users"."email" ILIKE '%alice%'"#),
            "{sql}"
        );

        let numeric_sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::Postgres, "42"))
                .build(DbBackend::Postgres)
        );
        assert!(
            numeric_sql.as_str().contains(r#""users"."id" = 42"#),
            "{numeric_sql}"
        );
    }

    #[test]
    fn mysql_team_member_keyword_condition_uses_match_against_and_id_match() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::MySql, "alice"))
                .build(DbBackend::MySql)
        );
        assert!(sql.as_str().contains("MATCH("), "{sql}");
        assert!(sql.as_str().contains("`users`.`username`"), "{sql}");
        assert!(sql.as_str().contains("`users`.`email`"), "{sql}");
        assert!(
            sql.as_str()
                .contains(r#"AGAINST ('\"alice\"' IN BOOLEAN MODE)"#),
            "{sql}"
        );

        let numeric_sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::MySql, "42"))
                .build(DbBackend::MySql)
        );
        assert!(!numeric_sql.as_str().contains("MATCH("), "{numeric_sql}");
        assert!(
            numeric_sql.as_str().contains("`users`.`id` = 42"),
            "{numeric_sql}"
        );
    }

    #[test]
    fn mysql_team_member_keyword_condition_falls_back_to_like_for_short_queries() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::MySql, "be"))
                .build(DbBackend::MySql)
        );

        assert!(!sql.as_str().contains("MATCH("), "{sql}");
        assert!(
            sql.as_str()
                .contains("LOWER(`users`.`username`) LIKE '%be%'"),
            "{sql}"
        );
        assert!(
            sql.as_str().contains("LOWER(`users`.`email`) LIKE '%be%'"),
            "{sql}"
        );
    }

    #[test]
    fn mysql_team_member_keyword_condition_falls_back_to_like_for_punctuation() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::MySql, "end-u"))
                .build(DbBackend::MySql)
        );

        assert!(!sql.as_str().contains("MATCH("), "{sql}");
        assert!(
            sql.as_str()
                .contains("LOWER(`users`.`username`) LIKE '%end-u%'"),
            "{sql}"
        );
        assert!(
            sql.as_str()
                .contains("LOWER(`users`.`email`) LIKE '%end-u%'"),
            "{sql}"
        );
    }

    #[test]
    fn sqlite_team_member_keyword_condition_qualifies_user_id_for_join_queries() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::Sqlite, "naly"))
                .build(DbBackend::Sqlite)
        );

        assert!(
            sql.as_str()
                .contains(r#""users"."id" IN (SELECT "rowid" FROM "users_search_fts""#),
            "{sql}"
        );
    }

    #[test]
    fn sqlite_team_member_keyword_condition_falls_back_to_like_for_short_queries() {
        let sql: String = format!(
            "{}",
            TeamMember::find()
                .inner_join(user::Entity)
                .filter(team_member_keyword_condition(DbBackend::Sqlite, "be"))
                .build(DbBackend::Sqlite)
        );

        assert!(!sql.as_str().contains(r#""users_search_fts""#), "{sql}");
        assert!(
            sql.as_str()
                .contains(r#"LOWER("users"."username") LIKE '%be%'"#),
            "{sql}"
        );
        assert!(
            sql.as_str()
                .contains(r#"LOWER("users"."email") LIKE '%be%'"#),
            "{sql}"
        );
    }
}
