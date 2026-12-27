//! 仓储模块：`tag_repo`。

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set, sea_query::Expr,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::tag::{self, Entity as Tag};
use aster_drive_model::types::TagScopeType;
use aster_forge_api::{CursorPage, PageLimit, SortOrderNameIdCursor};
use aster_forge_db::search_query::lower_like_condition;

/// Inserts a new tag with `sort_order` 0; duplicate display names within the
/// same scope are the caller's concern, not enforced here.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn create(
    db: &DatabaseConnection,
    scope_type: TagScopeType,
    owner_user_id: Option<i64>,
    team_id: Option<i64>,
    name: &str,
    normalized_name: &str,
    color: &str,
) -> Result<tag::Model> {
    let now = Utc::now();
    tag::ActiveModel {
        scope_type: Set(scope_type),
        owner_user_id: Set(owner_user_id),
        team_id: Set(team_id),
        name: Set(name.to_string()),
        normalized_name: Set(normalized_name.to_string()),
        color: Set(color.to_string()),
        sort_order: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(AsterError::from)
}

/// Loads a tag by id, returning `record_not_found` when absent.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<tag::Model> {
    Tag::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found("tag not found"))
}

/// Loads the requested tags ordered by `sort_order` then name. An empty id list
/// short-circuits to an empty vector; missing ids are silently dropped.
pub async fn find_by_ids(db: &DatabaseConnection, ids: &[i64]) -> Result<Vec<tag::Model>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }

    Tag::find()
        .filter(tag::Column::Id.is_in(ids.iter().copied()))
        .order_by_asc(tag::Column::SortOrder)
        .order_by_asc(tag::Column::Name)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists all personal-scope tags of a user, ordered by `sort_order` then name.
pub async fn list_personal(db: &DatabaseConnection, owner_user_id: i64) -> Result<Vec<tag::Model>> {
    Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Personal))
        .filter(tag::Column::OwnerUserId.eq(owner_user_id))
        .order_by_asc(tag::Column::SortOrder)
        .order_by_asc(tag::Column::Name)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of a user's personal tags, optionally filtered by a
/// case-insensitive normalized-name substring, ordered by `sort_order`, `name`
/// and `id`, together with the total matching count.
pub async fn list_personal_cursor(
    db: &DatabaseConnection,
    owner_user_id: i64,
    limit: PageLimit,
    after: Option<(i32, String, i64)>,
    search: Option<&str>,
) -> Result<CursorPage<tag::Model, SortOrderNameIdCursor>> {
    let mut query = Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Personal))
        .filter(tag::Column::OwnerUserId.eq(owner_user_id));

    if let Some(search) = search.map(str::trim).filter(|search| !search.is_empty()) {
        query = query.filter(lower_like_condition(tag::Column::NormalizedName, search));
    }

    tag_page(db, query, limit, after).await
}

async fn tag_page(
    db: &DatabaseConnection,
    mut query: sea_orm::Select<Tag>,
    limit: PageLimit,
    after: Option<(i32, String, i64)>,
) -> Result<CursorPage<tag::Model, SortOrderNameIdCursor>> {
    let total = query.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    if let Some((after_sort_order, after_name, after_id)) = after {
        query = query.filter(
            Condition::any()
                .add(tag::Column::SortOrder.gt(after_sort_order))
                .add(
                    Condition::all()
                        .add(tag::Column::SortOrder.eq(after_sort_order))
                        .add(tag::Column::Name.gt(after_name.clone())),
                )
                .add(
                    Condition::all()
                        .add(tag::Column::SortOrder.eq(after_sort_order))
                        .add(tag::Column::Name.eq(after_name))
                        .add(tag::Column::Id.gt(after_id)),
                ),
        );
    }
    let items = query
        .order_by_asc(tag::Column::SortOrder)
        .order_by_asc(tag::Column::Name)
        .order_by_asc(tag::Column::Id)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |tag| {
        SortOrderNameIdCursor {
            sort_order: tag.sort_order,
            name: tag.name.clone(),
            id: tag.id,
        }
    }))
}

/// Lists all team-scope tags of a team, ordered by `sort_order` then name.
pub async fn list_team(db: &DatabaseConnection, team_id: i64) -> Result<Vec<tag::Model>> {
    Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Team))
        .filter(tag::Column::TeamId.eq(team_id))
        .order_by_asc(tag::Column::SortOrder)
        .order_by_asc(tag::Column::Name)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of a team's tags, optionally filtered by a
/// case-insensitive normalized-name substring, ordered by `sort_order`, `name`
/// and `id`, together with the total matching count.
pub async fn list_team_cursor(
    db: &DatabaseConnection,
    team_id: i64,
    limit: PageLimit,
    after: Option<(i32, String, i64)>,
    search: Option<&str>,
) -> Result<CursorPage<tag::Model, SortOrderNameIdCursor>> {
    let mut query = Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Team))
        .filter(tag::Column::TeamId.eq(team_id));

    if let Some(search) = search.map(str::trim).filter(|search| !search.is_empty()) {
        query = query.filter(lower_like_condition(tag::Column::NormalizedName, search));
    }

    tag_page(db, query, limit, after).await
}

/// Finds a user's personal tag by exact normalized name. Returns `None` when
/// the user has no such tag.
pub async fn find_personal_by_normalized_name(
    db: &DatabaseConnection,
    owner_user_id: i64,
    normalized_name: &str,
) -> Result<Option<tag::Model>> {
    Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Personal))
        .filter(tag::Column::OwnerUserId.eq(owner_user_id))
        .filter(tag::Column::NormalizedName.eq(normalized_name))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Finds a team's tag by exact normalized name. Returns `None` when the team
/// has no such tag.
pub async fn find_team_by_normalized_name(
    db: &DatabaseConnection,
    team_id: i64,
    normalized_name: &str,
) -> Result<Option<tag::Model>> {
    Tag::find()
        .filter(tag::Column::ScopeType.eq(TagScopeType::Team))
        .filter(tag::Column::TeamId.eq(team_id))
        .filter(tag::Column::NormalizedName.eq(normalized_name))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Persists the given tag model, replacing only the supplied fields (`None`
/// keeps the stored value) and refreshing `updated_at`.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn update(
    db: &DatabaseConnection,
    tag: tag::Model,
    name: Option<&str>,
    normalized_name: Option<&str>,
    color: Option<&str>,
) -> Result<tag::Model> {
    let mut active = tag.into_active_model();
    if let Some(name) = name {
        active.name = Set(name.to_string());
    }
    if let Some(normalized_name) = normalized_name {
        active.normalized_name = Set(normalized_name.to_string());
    }
    if let Some(color) = color {
        active.color = Set(color.to_string());
    }
    active.updated_at = Set(Utc::now());
    active.update(db).await.map_err(AsterError::from)
}

/// Deletes a tag by id; succeeds even when the id is absent.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    Tag::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Counts all tag rows across every scope and owner.
pub async fn count(db: &DatabaseConnection) -> Result<u64> {
    Tag::find().count(db).await.map_err(AsterError::from)
}

/// Refreshes a tag's `updated_at` to now; succeeds even when the id is absent.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch(db: &DatabaseConnection, id: i64) -> Result<()> {
    Tag::update_many()
        .col_expr(tag::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(tag::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}
