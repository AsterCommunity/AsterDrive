//! 仓储模块：`team_repo`。

use crate::api::pagination::AdminTeamSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::search_query::{
    escape_like_query, lower_like_condition, mysql_boolean_mode_query, sqlite_fts_match_condition,
    sqlite_match_query,
};
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
use aster_forge_db::transaction::InTransaction;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend,
    EntityTrait, ExprTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select,
    sea_query::{Expr, extension::postgres::PgExpr},
};

use aster_drive_model::entities::team::{self, Entity as Team};

const SQLITE_TEAMS_FTS_TABLE: &str = "teams_search_fts";

fn team_keyword_like_condition(query: &str) -> Condition {
    Condition::any()
        .add(lower_like_condition(
            (team::Entity, team::Column::Name),
            query,
        ))
        .add(lower_like_condition(
            (team::Entity, team::Column::Description),
            query,
        ))
}

pub(crate) fn team_keyword_condition(backend: DbBackend, query: &str) -> Condition {
    match backend {
        DbBackend::Postgres => {
            let pattern = format!("%{}%", escape_like_query(query));
            Condition::any()
                .add(Expr::col((team::Entity, team::Column::Name)).ilike(pattern.clone()))
                .add(Expr::col((team::Entity, team::Column::Description)).ilike(pattern))
        }
        DbBackend::MySql => mysql_boolean_mode_query(query)
            .map(|boolean_query| {
                Condition::all().add(Expr::cust_with_exprs(
                    "MATCH(?, ?) AGAINST (? IN BOOLEAN MODE)",
                    [
                        Expr::col((team::Entity, team::Column::Name)),
                        Expr::col((team::Entity, team::Column::Description)),
                        Expr::val(boolean_query),
                    ],
                ))
            })
            .unwrap_or_else(|| team_keyword_like_condition(query)),
        DbBackend::Sqlite => sqlite_match_query(query)
            .map(|match_query| {
                Condition::all().add(sqlite_fts_match_condition(
                    (team::Entity, team::Column::Id),
                    SQLITE_TEAMS_FTS_TABLE,
                    &match_query,
                ))
            })
            .unwrap_or_else(|| team_keyword_like_condition(query)),
        _ => team_keyword_like_condition(query),
    }
}

/// Inserts a new team row.
pub async fn create<C: ConnectionTrait>(db: &C, model: team::ActiveModel) -> Result<team::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Updates an existing team row.
pub async fn update<C: ConnectionTrait>(db: &C, model: team::ActiveModel) -> Result<team::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Finds a team by id, including archived teams.
///
/// Errors with `RecordNotFound` when the team does not exist.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<team::Model> {
    Team::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Locks a team row for quota-authoritative transaction ordering.
pub async fn lock_by_id<C: InTransaction>(db: &C, id: i64) -> Result<team::Model> {
    Team::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Finds a non-archived team by id.
///
/// Errors with `RecordNotFound` when the team does not exist or is archived.
pub async fn find_active_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<team::Model> {
    Team::find()
        .filter(team::Column::Id.eq(id))
        .filter(team::Column::ArchivedAt.is_null())
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Finds an archived team by id.
///
/// Errors with `RecordNotFound` when the team does not exist or is not archived.
pub async fn find_archived_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<team::Model> {
    Team::find()
        .filter(team::Column::Id.eq(id))
        .filter(team::Column::ArchivedAt.is_not_null())
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Finds a non-archived team by id with an exclusive row lock on PostgreSQL and MySQL.
///
/// Other backends fall back to an unlocked read. Errors with `RecordNotFound` when the
/// team does not exist or is archived.
pub async fn lock_active_by_id<C: InTransaction>(db: &C, id: i64) -> Result<team::Model> {
    Team::find()
        .filter(team::Column::Id.eq(id))
        .filter(team::Column::ArchivedAt.is_null())
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Finds an archived team by id with an exclusive row lock on PostgreSQL and MySQL.
///
/// Other backends fall back to an unlocked read. Errors with `RecordNotFound` when the
/// team does not exist or is not archived.
pub async fn lock_archived_by_id<C: InTransaction>(db: &C, id: i64) -> Result<team::Model> {
    Team::find()
        .filter(team::Column::Id.eq(id))
        .filter(team::Column::ArchivedAt.is_not_null())
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::record_not_found(format!("team #{id}")))
}

/// Lists every team, ordered by id ascending.
pub async fn find_all<C: ConnectionTrait>(db: &C) -> Result<Vec<team::Model>> {
    Team::find()
        .order_by_asc(team::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one admin keyset page of non-archived teams and the total count.
///
/// The keyword is matched against team name and description.
pub async fn find_active_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    keyword: Option<&str>,
    sort_by: AdminTeamSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<team::Model, StringIdCursor>> {
    find_paginated_by_archived_state(db, limit, after, keyword, false, sort_by, sort_order).await
}

/// Returns one admin keyset page of archived teams and the total count.
///
/// The keyword is matched against team name and description.
pub async fn find_archived_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    keyword: Option<&str>,
    sort_by: AdminTeamSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<team::Model, StringIdCursor>> {
    find_paginated_by_archived_state(db, limit, after, keyword, true, sort_by, sort_order).await
}

async fn find_paginated_by_archived_state(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    keyword: Option<&str>,
    archived: bool,
    sort_by: AdminTeamSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<team::Model, StringIdCursor>> {
    let backend = db.get_database_backend();
    let keyword = keyword.map(str::trim).filter(|keyword| !keyword.is_empty());
    let mut base = Team::find();
    base = if archived {
        base.filter(team::Column::ArchivedAt.is_not_null())
    } else {
        base.filter(team::Column::ArchivedAt.is_null())
    };
    if let Some(keyword) = keyword {
        base = base.filter(team_keyword_condition(backend, keyword));
    }
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut q = base;
    if let Some((value, id)) = after {
        q = q.filter(team_cursor_condition(&value, id, sort_by, sort_order)?);
    }
    let items = apply_admin_team_sort(q, sort_by, sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        StringIdCursor {
            value: team_cursor_value(last, sort_by),
            id: last.id,
        }
    }))
}

fn team_cursor_value(team: &team::Model, sort_by: AdminTeamSortBy) -> String {
    match sort_by {
        AdminTeamSortBy::Id => cursor::encode_cursor_value(&team.id),
        AdminTeamSortBy::Name => cursor::encode_cursor_value(&team.name),
        AdminTeamSortBy::StorageUsed => cursor::encode_cursor_value(&team.storage_used),
        AdminTeamSortBy::StorageQuota => cursor::encode_cursor_value(&team.storage_quota),
        AdminTeamSortBy::CreatedAt => cursor::encode_cursor_value(&team.created_at),
        AdminTeamSortBy::UpdatedAt => cursor::encode_cursor_value(&team.updated_at),
        AdminTeamSortBy::ArchivedAt => cursor::encode_cursor_value(&team.archived_at),
    }
}

fn team_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminTeamSortBy,
    sort_order: SortOrder,
) -> Result<sea_orm::Condition> {
    Ok(match sort_by {
        AdminTeamSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(value, "team")?;
            after_id(team::Column::Id, id, sort_order)
        }
        AdminTeamSortBy::Name => after_value(
            team::Column::Name,
            team::Column::Id,
            cursor::decode_cursor_value::<String>(value, "team")?,
            id,
            sort_order,
        ),
        AdminTeamSortBy::StorageUsed => after_value(
            team::Column::StorageUsed,
            team::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "team")?,
            id,
            sort_order,
        ),
        AdminTeamSortBy::StorageQuota => after_value(
            team::Column::StorageQuota,
            team::Column::Id,
            cursor::decode_cursor_value::<i64>(value, "team")?,
            id,
            sort_order,
        ),
        AdminTeamSortBy::CreatedAt => after_value(
            team::Column::CreatedAt,
            team::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team")?,
            id,
            sort_order,
        ),
        AdminTeamSortBy::UpdatedAt => after_value(
            team::Column::UpdatedAt,
            team::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "team")?,
            id,
            sort_order,
        ),
        AdminTeamSortBy::ArchivedAt => after_optional_value(
            team::Column::ArchivedAt,
            team::Column::Id,
            cursor::decode_cursor_value::<Option<chrono::DateTime<chrono::Utc>>>(value, "team")?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
    })
}

fn apply_admin_team_sort(
    query: Select<Team>,
    sort_by: AdminTeamSortBy,
    sort_order: SortOrder,
) -> Select<Team> {
    match sort_by {
        AdminTeamSortBy::Id => order_by_column(query, team::Column::Id, sort_order),
        AdminTeamSortBy::Name => {
            order_by_column_with_id(query, team::Column::Name, sort_order, team::Column::Id)
        }
        AdminTeamSortBy::StorageUsed => order_by_column_with_id(
            query,
            team::Column::StorageUsed,
            sort_order,
            team::Column::Id,
        ),
        AdminTeamSortBy::StorageQuota => order_by_column_with_id(
            query,
            team::Column::StorageQuota,
            sort_order,
            team::Column::Id,
        ),
        AdminTeamSortBy::CreatedAt => {
            order_by_column_with_id(query, team::Column::CreatedAt, sort_order, team::Column::Id)
        }
        AdminTeamSortBy::UpdatedAt => {
            order_by_column_with_id(query, team::Column::UpdatedAt, sort_order, team::Column::Id)
        }
        AdminTeamSortBy::ArchivedAt => order_by_column_with_nulls(
            query,
            team::Column::ArchivedAt,
            sort_order,
            NullPlacement::Last,
            team::Column::Id,
        ),
    }
}

/// Lists teams archived before the given time, oldest archive first.
pub async fn find_archived_before<C: ConnectionTrait>(
    db: &C,
    before: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<team::Model>> {
    Team::find()
        .filter(team::Column::ArchivedAt.is_not_null())
        .filter(team::Column::ArchivedAt.lt(before))
        .order_by_asc(team::Column::ArchivedAt)
        .order_by_asc(team::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Deletes a team row by id.
///
/// Errors with `RecordNotFound` when no row with the id exists.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = Team::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("team #{id}")));
    }
    Ok(())
}

/// Counts the teams assigned to a policy group.
pub async fn count_by_policy_group<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
) -> Result<u64> {
    Team::find()
        .filter(team::Column::PolicyGroupId.eq(policy_group_id))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Moves every team from one policy group to another, returning the updated row count.
///
/// Archived teams are migrated as well: restoring one later must not resurrect an
/// obsolete or deleted policy group binding.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn migrate_policy_group_assignments<C: ConnectionTrait>(
    db: &C,
    source_group_id: i64,
    target_group_id: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<u64> {
    let result = Team::update_many()
        .col_expr(
            team::Column::PolicyGroupId,
            Expr::value(Some(target_group_id)),
        )
        .col_expr(team::Column::UpdatedAt, Expr::value(now))
        .filter(team::Column::PolicyGroupId.eq(source_group_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Fast-fail quota precheck for a non-archived team; quota `0` means unlimited.
///
/// Not atomic under concurrency: the authoritative compare-and-swap happens in
/// `update_storage_used`.
pub async fn check_quota<C: ConnectionTrait>(db: &C, team_id: i64, needed_size: i64) -> Result<()> {
    let team = find_active_by_id(db, team_id).await?;
    let projected_storage_used = team.storage_used.checked_add(needed_size).ok_or_else(|| {
        AsterError::internal_error(format!(
            "team storage usage overflow: used {}, delta {}",
            team.storage_used, needed_size
        ))
    })?;
    if team.storage_quota > 0 && projected_storage_used > team.storage_quota {
        return Err(AsterError::storage_quota_exceeded(format!(
            "team quota {}, used {}, need {}",
            team.storage_quota, team.storage_used, needed_size
        )));
    }
    Ok(())
}

/// Atomically applies a delta to a team's recorded storage usage in bytes.
///
/// Positive deltas are guarded by a SQL compare-and-swap against the quota (`0` means
/// unlimited); negative deltas saturate at zero. When no row is updated, the error is
/// quota-exceeded or `RecordNotFound` depending on the current state.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn update_storage_used<C: ConnectionTrait>(db: &C, id: i64, delta: i64) -> Result<()> {
    let expr = if delta >= 0 {
        Expr::col(team::Column::StorageUsed).add(delta)
    } else {
        let decrement_by = delta.saturating_neg();
        Expr::case(Expr::col(team::Column::StorageUsed).lt(decrement_by), 0)
            .finally(Expr::col(team::Column::StorageUsed).sub(decrement_by))
            .into()
    };

    let mut query = Team::update_many()
        .col_expr(team::Column::StorageUsed, expr)
        .filter(team::Column::Id.eq(id));

    if delta >= 0 {
        query = query.filter(
            Condition::any().add(team::Column::StorageQuota.eq(0)).add(
                Expr::col(team::Column::StorageUsed)
                    .add(delta)
                    .lte(Expr::col(team::Column::StorageQuota)),
            ),
        );
    }

    let result = query.exec(db).await.map_err(AsterError::from)?;

    if result.rows_affected == 0 {
        if delta >= 0 {
            let team = find_by_id(db, id).await?;
            let projected_storage_used = team.storage_used.checked_add(delta).ok_or_else(|| {
                AsterError::internal_error(format!(
                    "team storage usage overflow: used {}, delta {}",
                    team.storage_used, delta
                ))
            })?;
            if team.storage_quota > 0 && projected_storage_used > team.storage_quota {
                return Err(AsterError::storage_quota_exceeded(format!(
                    "team quota {}, used {}, need {}",
                    team.storage_quota, team.storage_used, delta
                )));
            }
        }
        return Err(AsterError::record_not_found(format!("team #{id}")));
    }

    Ok(())
}

/// Overwrites a team's recorded storage usage in bytes.
///
/// Errors with `RecordNotFound` when the team does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn set_storage_used<C: ConnectionTrait>(db: &C, id: i64, value: i64) -> Result<()> {
    let result = Team::update_many()
        .col_expr(team::Column::StorageUsed, Expr::value(value))
        .filter(team::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;

    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("team #{id}")));
    }

    Ok(())
}

/// Same authoritative row used by charging; acquire the lock before recounting.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub(crate) async fn lock_storage_used<C: ConnectionTrait>(db: &C, id: i64) -> Result<Option<i64>> {
    Team::update_many()
        .col_expr(
            team::Column::StorageUsed,
            Expr::col(team::Column::StorageUsed),
        )
        .filter(team::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Team::find_by_id(id)
        .select_only()
        .column(team::Column::StorageUsed)
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DbBackend, QueryTrait};

    #[test]
    fn postgres_team_keyword_condition_uses_ilike() {
        let sql: String = format!(
            "{}",
            Team::find()
                .filter(team_keyword_condition(DbBackend::Postgres, "ops"))
                .build(DbBackend::Postgres)
        );

        assert!(
            sql.as_str().contains(r#""teams"."name" ILIKE '%ops%'"#),
            "{sql}"
        );
        assert!(
            sql.as_str()
                .contains(r#""teams"."description" ILIKE '%ops%'"#),
            "{sql}"
        );
    }

    #[test]
    fn mysql_team_keyword_condition_uses_match_against() {
        let sql: String = format!(
            "{}",
            Team::find()
                .filter(team_keyword_condition(DbBackend::MySql, "ops"))
                .build(DbBackend::MySql)
        );

        assert!(sql.as_str().contains("MATCH("), "{sql}");
        assert!(sql.as_str().contains("`teams`.`name`"), "{sql}");
        assert!(sql.as_str().contains("`teams`.`description`"), "{sql}");
        assert!(
            sql.as_str()
                .contains(r#"AGAINST ('\"ops\"' IN BOOLEAN MODE)"#),
            "{sql}"
        );
    }

    #[test]
    fn mysql_team_keyword_condition_falls_back_to_like_for_punctuation() {
        let sql: String = format!(
            "{}",
            Team::find()
                .filter(team_keyword_condition(DbBackend::MySql, "ops-core"))
                .build(DbBackend::MySql)
        );

        assert!(!sql.as_str().contains("MATCH("), "{sql}");
        assert!(
            sql.as_str()
                .contains("LOWER(`teams`.`name`) LIKE '%ops-core%'"),
            "{sql}"
        );
        assert!(
            sql.as_str()
                .contains("LOWER(`teams`.`description`) LIKE '%ops-core%'"),
            "{sql}"
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn team_row(id: i64) -> team::Model {
        let now = chrono::Utc::now();
        team::Model {
            id,
            name: format!("team{id}"),
            description: String::new(),
            created_by: 1,
            storage_used: 0,
            storage_quota: 0,
            policy_group_id: None,
            created_at: now,
            updated_at: now,
            archived_at: None,
        }
    }

    /// `lock_active_by_id` takes the row lock through Forge's `LockingSelect` on PostgreSQL
    /// and MySQL; SQLite has no row locks.
    #[tokio::test]
    async fn lock_active_by_id_locks_on_server_backends() {
        for (backend, locks) in [
            (DbBackend::Postgres, true),
            (DbBackend::MySql, true),
            (DbBackend::Sqlite, false),
        ] {
            let mut db =
                sea_orm::MockDatabase::new(backend).append_query_results([vec![team_row(42)]]);
            if backend == DbBackend::Postgres {
                // Forge's `commit` probes a PostgreSQL transaction before COMMIT.
                db = db.append_exec_results([sea_orm::MockExecResult::default()]);
            }
            let db = db.into_connection();
            let locked = aster_forge_db::transaction::with_transaction(&db, async |txn| {
                lock_active_by_id(txn, 42).await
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
}
