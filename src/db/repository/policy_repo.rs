//! 仓储模块：`policy_repo`。

use chrono::Utc;
use crate::api::pagination::AdminPolicySortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::storage_policy::{self, Entity as StoragePolicy};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::lock::LockingSelect;
use aster_forge_db::sort::{order_by_column, order_by_column_with_id};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QueryOrder, Select, Set, sea_query::Expr,
};

/// Loads a storage policy by id, returning the product's policy-not-found error
/// when absent.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<storage_policy::Model> {
    StoragePolicy::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::storage_policy_not_found(format!("policy #{id}")))
}

/// Loads a policy under an exclusive row lock inside the caller's transaction
/// (row locking only on PostgreSQL/MySQL; SQLite relies on its single-writer
/// semantics). Returns the policy-not-found error when absent.
pub async fn lock_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<storage_policy::Model> {
    StoragePolicy::find_by_id(id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::storage_policy_not_found(format!("policy #{id}")))
}

/// Returns the policy flagged as default (lowest id wins if several exist), or
/// `None` when no default is set.
pub async fn find_default<C: ConnectionTrait>(db: &C) -> Result<Option<storage_policy::Model>> {
    StoragePolicy::find()
        .filter(storage_policy::Column::IsDefault.eq(true))
        .order_by_asc(storage_policy::Column::Id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists every storage policy ordered by id.
pub async fn find_all<C: ConnectionTrait>(db: &C) -> Result<Vec<storage_policy::Model>> {
    StoragePolicy::find()
        .order_by_asc(storage_policy::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of policies, optionally filtered by a
/// case-insensitive name substring, ordered by the requested admin sort key
/// (tie-broken by id), together with the total matching count.
pub async fn find_paginated(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminPolicySortBy,
    sort_order: SortOrder,
    keyword: Option<&str>,
) -> Result<CursorPage<storage_policy::Model, StringIdCursor>> {
    let mut base = StoragePolicy::find();
    if let Some(keyword) = keyword.map(str::trim).filter(|value| !value.is_empty()) {
        base = base.filter(aster_forge_db::search_query::lower_like_condition(
            storage_policy::Column::Name,
            keyword,
        ));
    }
    let base = apply_admin_policy_sort(base, sort_by, sort_order);
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    let query = apply_admin_policy_cursor(base, sort_by, sort_order, after.as_ref())?;
    let items = query
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(
        items,
        total,
        limit,
        |policy| StringIdCursor {
            value: admin_policy_cursor_value(policy, sort_by),
            id: policy.id,
        },
    ))
}

fn admin_policy_cursor_value(policy: &storage_policy::Model, sort_by: AdminPolicySortBy) -> String {
    match sort_by {
        AdminPolicySortBy::Id => cursor::encode_cursor_value(&policy.id),
        AdminPolicySortBy::Name => cursor::encode_cursor_value(&policy.name),
        AdminPolicySortBy::ConnectorId => cursor::encode_cursor_value(&policy.connector_id),
        AdminPolicySortBy::IsDefault => cursor::encode_cursor_value(&policy.is_default),
        AdminPolicySortBy::CreatedAt => cursor::encode_cursor_value(&policy.created_at),
        AdminPolicySortBy::UpdatedAt => cursor::encode_cursor_value(&policy.updated_at),
    }
}

fn apply_admin_policy_cursor(
    query: Select<StoragePolicy>,
    sort_by: AdminPolicySortBy,
    sort_order: SortOrder,
    after: Option<&(String, i64)>,
) -> Result<Select<StoragePolicy>> {
    let Some((raw, id)) = after else {
        return Ok(query);
    };
    let id = *id;
    let query = match sort_by {
        AdminPolicySortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(raw, "admin policy")?;
            query.filter(cursor::after_id(storage_policy::Column::Id, id, sort_order))
        }
        AdminPolicySortBy::Name => {
            let value = cursor::decode_cursor_value::<String>(raw, "admin policy")?;
            query.filter(cursor::after_value(
                storage_policy::Column::Name,
                storage_policy::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminPolicySortBy::ConnectorId => {
            let value = cursor::decode_cursor_value::<String>(raw, "admin policy")?;
            query.filter(cursor::after_value(
                storage_policy::Column::ConnectorId,
                storage_policy::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminPolicySortBy::IsDefault => {
            let value = cursor::decode_cursor_value::<bool>(raw, "admin policy")?;
            query.filter(cursor::after_value(
                storage_policy::Column::IsDefault,
                storage_policy::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminPolicySortBy::CreatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "admin policy")?;
            query.filter(cursor::after_value(
                storage_policy::Column::CreatedAt,
                storage_policy::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
        AdminPolicySortBy::UpdatedAt => {
            let value =
                cursor::decode_cursor_value::<chrono::DateTime<Utc>>(raw, "admin policy")?;
            query.filter(cursor::after_value(
                storage_policy::Column::UpdatedAt,
                storage_policy::Column::Id,
                value,
                id,
                sort_order,
            ))
        }
    };
    Ok(query)
}

fn apply_admin_policy_sort(
    query: Select<StoragePolicy>,
    sort_by: AdminPolicySortBy,
    sort_order: SortOrder,
) -> Select<StoragePolicy> {
    match sort_by {
        AdminPolicySortBy::Id => order_by_column(query, storage_policy::Column::Id, sort_order),
        AdminPolicySortBy::Name => order_by_column_with_id(
            query,
            storage_policy::Column::Name,
            sort_order,
            storage_policy::Column::Id,
        ),
        AdminPolicySortBy::ConnectorId => order_by_column_with_id(
            query,
            storage_policy::Column::ConnectorId,
            sort_order,
            storage_policy::Column::Id,
        ),
        AdminPolicySortBy::IsDefault => order_by_column_with_id(
            query,
            storage_policy::Column::IsDefault,
            sort_order,
            storage_policy::Column::Id,
        ),
        AdminPolicySortBy::CreatedAt => order_by_column_with_id(
            query,
            storage_policy::Column::CreatedAt,
            sort_order,
            storage_policy::Column::Id,
        ),
        AdminPolicySortBy::UpdatedAt => order_by_column_with_id(
            query,
            storage_policy::Column::UpdatedAt,
            sort_order,
            storage_policy::Column::Id,
        ),
    }
}

/// Inserts a new storage policy from the given active model.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: storage_policy::ActiveModel,
) -> Result<storage_policy::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// 清除所有系统策略的 is_default（新 default 设置前调用）
pub async fn clear_system_default<C: ConnectionTrait>(db: &C) -> Result<()> {
    let defaults = StoragePolicy::find()
        .filter(storage_policy::Column::IsDefault.eq(true))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    for m in defaults {
        let mut active: storage_policy::ActiveModel = m.into();
        active.is_default = Set(false);
        active.update(db).await.map_err(AsterError::from)?;
    }
    Ok(())
}

/// Verifies the policy exists, then makes it the only default in a single
/// statement (its `is_default` true, every other policy's false).
pub async fn set_only_default<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    find_by_id(db, id).await?;

    StoragePolicy::update_many()
        .col_expr(
            storage_policy::Column::IsDefault,
            Expr::case(Expr::col(storage_policy::Column::Id).eq(id), true)
                .finally(false)
                .into(),
        )
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Moves a policy onto a different storage connector: replaces the connector id
/// and stored connector configuration and refreshes `updated_at`. Reads and
/// writes of existing content are the caller's migration concern.
pub async fn promote_connector<C: ConnectionTrait>(
    db: &C,
    policy: storage_policy::Model,
    target_connector_id: String,
    storage_config: aster_drive_model::types::StoredStoragePolicyConfig,
) -> Result<storage_policy::Model> {
    let mut active: storage_policy::ActiveModel = policy.into();
    active.connector_id = Set(target_connector_id);
    active.storage_config = Set(storage_config);
    active.updated_at = Set(chrono::Utc::now());
    active.update(db).await.map_err(AsterError::from)
}

/// Deletes a policy by id, returning the policy-not-found error when absent.
pub async fn delete<C: ConnectionTrait>(db: &C, id: i64) -> Result<()> {
    let result = StoragePolicy::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::storage_policy_not_found(format!(
            "policy #{id}"
        )));
    }
    Ok(())
}
