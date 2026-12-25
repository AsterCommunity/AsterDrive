//! 仓储模块：`team_member_repo`。

use chrono::Utc;
use aster_forge_db::lock::LockingSelect;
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

/// Ordering override for user team membership listings; defaults to `UpdatedAt DESC` when unset.
pub type UserTeamMembershipOrder = (team_member::Column, Order);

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
pub(crate) async fn find_by_team_and_user_for_authorization<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    user_id: i64,
    for_update: bool,
) -> Result<Option<team_member::Model>> {
    let query = TeamMember::find()
        .filter(team_member::Column::TeamId.eq(team_id))
        .filter(team_member::Column::UserId.eq(user_id));
    let query = if for_update {
        query.for_update_on(db.get_database_backend())
    } else {
        query
    };
    query.one(db).await.map_err(AsterError::from)
}

/// Lists the user's memberships in non-archived teams together with the team rows.
pub async fn list_by_user_with_team(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_team_filtered(db, user_id, None, None, None, None).await
}

/// Lists the user's memberships in non-archived teams with optional team keyword
/// filtering, paging, and ordering.
pub async fn list_by_user_with_team_filtered(
    db: &DatabaseConnection,
    user_id: i64,
    keyword: Option<&str>,
    limit: Option<u64>,
    offset: Option<u64>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_team_for_archived_state(db, user_id, false, keyword, limit, offset, order)
        .await
}

/// Lists the user's memberships in archived teams together with the team rows.
pub async fn list_by_user_with_archived_team(
    db: &DatabaseConnection,
    user_id: i64,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_archived_team_filtered(db, user_id, None, None, None, None).await
}

/// Lists the user's memberships in archived teams with optional team keyword filtering,
/// paging, and ordering.
pub async fn list_by_user_with_archived_team_filtered(
    db: &DatabaseConnection,
    user_id: i64,
    keyword: Option<&str>,
    limit: Option<u64>,
    offset: Option<u64>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    list_by_user_with_team_for_archived_state(db, user_id, true, keyword, limit, offset, order)
        .await
}

async fn list_by_user_with_team_for_archived_state(
    db: &DatabaseConnection,
    user_id: i64,
    archived: bool,
    keyword: Option<&str>,
    limit: Option<u64>,
    offset: Option<u64>,
    order: Option<UserTeamMembershipOrder>,
) -> Result<Vec<(team_member::Model, team::Model)>> {
    let backend = db.get_database_backend();
    let mut query = TeamMember::find()
        .inner_join(team::Entity)
        .select_also(team::Entity)
        .filter(team_member::Column::UserId.eq(user_id));

    let (order_column, order_direction) =
        order.unwrap_or((team_member::Column::UpdatedAt, Order::Desc));
    query = query.order_by(order_column, order_direction);

    query = if archived {
        query.filter(team::Column::ArchivedAt.is_not_null())
    } else {
        query.filter(team::Column::ArchivedAt.is_null())
    };

    if let Some(keyword) = keyword.map(str::trim).filter(|keyword| !keyword.is_empty()) {
        query = query.filter(team_keyword_condition(backend, keyword));
    }

    if let Some(offset) = offset {
        query = query.offset(offset);
    }

    if let Some(limit) = limit {
        query = query.limit(limit);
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

/// Returns one admin keyset page of a team's memberships with user rows and the filtered total.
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

    let base = apply_admin_team_member_sort(base, filters.sort_by, filters.sort_order);
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    let query = apply_admin_team_member_cursor(
        base,
        filters.sort_by,
        filters.sort_order,
        after.as_ref(),
    )?;
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .filter_map(|(membership, user)| user.map(|user| (membership, user)))
        .collect::<Vec<_>>();
    let sort_by = filters.sort_by;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        move |(membership, user)| StringIdCursor {
            value: admin_team_member_cursor_value(membership, user, sort_by),
            id: user.id,
        },
    ))
}

fn team_member_role_rank(role: TeamMemberRole) -> i32 {
    match role {
        TeamMemberRole::Owner => 0,
        TeamMemberRole::Admin => 1,
        TeamMemberRole::Member => 2,
    }
}

fn admin_team_member_cursor_value(
    membership: &team_member::Model,
    user: &user::Model,
    sort_by: AdminTeamMemberSortBy,
) -> String {
    match sort_by {
        AdminTeamMemberSortBy::Username => cursor::encode_cursor_value(&user.username),
        AdminTeamMemberSortBy::Email => cursor::encode_cursor_value(&user.email),
        AdminTeamMemberSortBy::Role => {
            cursor::encode_cursor_value(&team_member_role_rank(membership.role))
        }
        AdminTeamMemberSortBy::Status => cursor::encode_cursor_value(&user.status),
        AdminTeamMemberSortBy::CreatedAt => cursor::encode_cursor_value(&membership.created_at),
        AdminTeamMemberSortBy::UpdatedAt => cursor::encode_cursor_value(&membership.updated_at),
    }
}

fn apply_admin_team_member_cursor(
    query: sea_orm::SelectTwo<team_member::Entity, user::Entity>,
    sort_by: AdminTeamMemberSortBy,
    sort_order: SortOrder,
    after: Option<&(String, i64)>,
) -> Result<sea_orm::SelectTwo<team_member::Entity, user::Entity>> {
    let Some((raw, id)) = after else {
        return Ok(query);
    };
    let id = *id;
    let query = match sort_by {
        AdminTeamMemberSortBy::Username => {
            let value = cursor::decode_cursor_value::<String>(raw, "team member")?;
            query.filter(cursor::after_value(
                user::Column::Username,
                user::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminTeamMemberSortBy::Email => {
            let value = cursor::decode_cursor_value::<String>(raw, "team member")?;
            query.filter(cursor::after_value(
                user::Column::Email,
                user::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminTeamMemberSortBy::Status => {
            let value = cursor::decode_cursor_value::<UserStatus>(raw, "team member")?;
            query.filter(cursor::after_value(
                user::Column::Status,
                user::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminTeamMemberSortBy::CreatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "team member")?;
            query.filter(cursor::after_value(
                team_member::Column::CreatedAt,
                user::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminTeamMemberSortBy::UpdatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "team member")?;
            query.filter(cursor::after_value(
                team_member::Column::UpdatedAt,
                user::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminTeamMemberSortBy::Role => {
            let rank = cursor::decode_cursor_value::<i32>(raw, "team member")?;
            let ordered_after = match sort_order {
                SortOrder::Asc => team_member_role_rank_expr().gt(rank),
                SortOrder::Desc => team_member_role_rank_expr().lt(rank),
            };
            query.filter(
                Condition::any()
                    .add(ordered_after)
                    .add(
                        Condition::all()
                            .add(team_member_role_rank_expr().eq(rank))
                            .add(cursor::after_id(user::Column::Id, id, sort_order)),
                    ),
            )
        }
    };
    Ok(query)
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
                aster_forge_api::SortOrder::Asc => {
                    query.order_by(team_member_role_rank_expr(), Order::Asc)
                }
                aster_forge_api::SortOrder::Desc => {
                    query.order_by(team_member_role_rank_expr(), Order::Desc)
                }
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
