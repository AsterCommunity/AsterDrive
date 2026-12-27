//! 仓储模块：`managed_follower_repo`。

use crate::api::pagination::AdminRemoteNodeSortBy;
use crate::db::repository::cursor;
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::managed_follower::{self, Entity as ManagedFollower};
use aster_forge_api::{CursorPage, PageLimit, SortOrder, StringIdCursor};
use aster_forge_db::sort::{
    NullPlacement, after_id, after_optional_value, after_value, order_by_column,
    order_by_column_with_id, order_by_column_with_nulls,
};
use sea_orm::sea_query::{Condition, Expr};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Select,
};

/// Loads a managed follower node by id, returning `record_not_found` when absent.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: i64) -> Result<managed_follower::Model> {
    ManagedFollower::find_by_id(id)
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("managed_follower #{id}")))
}

/// Resolves a follower node by the access key it authenticates with. Returns
/// `None` when no node carries the key.
pub async fn find_by_access_key(
    db: &DatabaseConnection,
    access_key: &str,
) -> Result<Option<managed_follower::Model>> {
    ManagedFollower::find()
        .filter(managed_follower::Column::AccessKey.eq(access_key))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Lists every managed follower node, newest registrations first.
pub async fn find_all(db: &DatabaseConnection) -> Result<Vec<managed_follower::Model>> {
    ManagedFollower::find()
        .order_by_desc(managed_follower::Column::CreatedAt)
        .order_by_desc(managed_follower::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Returns one keyset page of follower nodes ordered by the requested admin
/// sort key (tie-broken by id), together with the total matching count.
pub async fn find_paginated_cursor(
    db: &DatabaseConnection,
    limit: PageLimit,
    after: Option<(String, i64)>,
    sort_by: AdminRemoteNodeSortBy,
    sort_order: SortOrder,
) -> Result<CursorPage<managed_follower::Model, StringIdCursor>> {
    let base = ManagedFollower::find();
    let total = base.clone().count(db).await.map_err(AsterError::from)?;
    if total == 0 {
        return Ok(CursorPage::new(Vec::new(), 0, limit.get(), None));
    }
    let mut query = base;
    if let Some((value, id)) = after {
        query = query.filter(remote_node_cursor_condition(
            &value, id, sort_by, sort_order,
        )?);
    }
    let items = apply_admin_remote_node_sort(query, sort_by, sort_order)
        .limit(limit.overfetch())
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(CursorPage::from_overfetch(items, total, limit, |last| {
        StringIdCursor {
            value: remote_node_cursor_value(last, sort_by),
            id: last.id,
        }
    }))
}

fn remote_node_cursor_value(
    node: &managed_follower::Model,
    sort_by: AdminRemoteNodeSortBy,
) -> String {
    match sort_by {
        AdminRemoteNodeSortBy::Id => cursor::encode_cursor_value(&node.id),
        AdminRemoteNodeSortBy::Name => cursor::encode_cursor_value(&node.name),
        AdminRemoteNodeSortBy::BaseUrl => cursor::encode_cursor_value(&node.base_url),
        AdminRemoteNodeSortBy::IsEnabled => cursor::encode_cursor_value(&node.is_enabled),
        AdminRemoteNodeSortBy::LastProbeAt => cursor::encode_cursor_value(&node.last_probe_at),
        AdminRemoteNodeSortBy::CreatedAt => cursor::encode_cursor_value(&node.created_at),
        AdminRemoteNodeSortBy::UpdatedAt => cursor::encode_cursor_value(&node.updated_at),
    }
}

fn remote_node_cursor_condition(
    value: &str,
    id: i64,
    sort_by: AdminRemoteNodeSortBy,
    sort_order: SortOrder,
) -> Result<sea_orm::Condition> {
    Ok(match sort_by {
        AdminRemoteNodeSortBy::Id => {
            let _: i64 = cursor::decode_cursor_value(value, "remote node")?;
            after_id(managed_follower::Column::Id, id, sort_order)
        }
        AdminRemoteNodeSortBy::Name => after_value(
            managed_follower::Column::Name,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<String>(value, "remote node")?,
            id,
            sort_order,
        ),
        AdminRemoteNodeSortBy::BaseUrl => after_value(
            managed_follower::Column::BaseUrl,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<String>(value, "remote node")?,
            id,
            sort_order,
        ),
        AdminRemoteNodeSortBy::IsEnabled => after_value(
            managed_follower::Column::IsEnabled,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<bool>(value, "remote node")?,
            id,
            sort_order,
        ),
        AdminRemoteNodeSortBy::LastProbeAt => after_optional_value(
            managed_follower::Column::LastProbeAt,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<Option<chrono::DateTime<chrono::Utc>>>(
                value,
                "remote node",
            )?,
            id,
            sort_order,
            NullPlacement::Last,
        ),
        AdminRemoteNodeSortBy::CreatedAt => after_value(
            managed_follower::Column::CreatedAt,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "remote node")?,
            id,
            sort_order,
        ),
        AdminRemoteNodeSortBy::UpdatedAt => after_value(
            managed_follower::Column::UpdatedAt,
            managed_follower::Column::Id,
            cursor::decode_cursor_value::<chrono::DateTime<chrono::Utc>>(value, "remote node")?,
            id,
            sort_order,
        ),
    })
}

fn apply_admin_remote_node_sort(
    query: Select<ManagedFollower>,
    sort_by: AdminRemoteNodeSortBy,
    sort_order: SortOrder,
) -> Select<ManagedFollower> {
    match sort_by {
        AdminRemoteNodeSortBy::Id => {
            order_by_column(query, managed_follower::Column::Id, sort_order)
        }
        AdminRemoteNodeSortBy::Name => order_by_column_with_id(
            query,
            managed_follower::Column::Name,
            sort_order,
            managed_follower::Column::Id,
        ),
        AdminRemoteNodeSortBy::BaseUrl => order_by_column_with_id(
            query,
            managed_follower::Column::BaseUrl,
            sort_order,
            managed_follower::Column::Id,
        ),
        AdminRemoteNodeSortBy::IsEnabled => order_by_column_with_id(
            query,
            managed_follower::Column::IsEnabled,
            sort_order,
            managed_follower::Column::Id,
        ),
        AdminRemoteNodeSortBy::LastProbeAt => order_by_column_with_nulls(
            query,
            managed_follower::Column::LastProbeAt,
            sort_order,
            NullPlacement::Last,
            managed_follower::Column::Id,
        ),
        AdminRemoteNodeSortBy::CreatedAt => order_by_column_with_id(
            query,
            managed_follower::Column::CreatedAt,
            sort_order,
            managed_follower::Column::Id,
        ),
        AdminRemoteNodeSortBy::UpdatedAt => order_by_column_with_id(
            query,
            managed_follower::Column::UpdatedAt,
            sort_order,
            managed_follower::Column::Id,
        ),
    }
}

/// Registers a new managed follower node from the given active model.
pub async fn create(
    db: &DatabaseConnection,
    model: managed_follower::ActiveModel,
) -> Result<managed_follower::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given follower model's changed fields.
pub async fn update(
    db: &DatabaseConnection,
    model: managed_follower::ActiveModel,
) -> Result<managed_follower::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Deletes a follower node by id, returning `record_not_found` when absent.
pub async fn delete(db: &DatabaseConnection, id: i64) -> Result<()> {
    let result = ManagedFollower::delete_by_id(id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!(
            "managed_follower #{id}"
        )));
    }
    Ok(())
}

/// Records the latest probe outcome (capabilities, error detail and probe time,
/// `None` meaning no successful probe) and returns the reloaded row.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_probe_result(
    db: &DatabaseConnection,
    id: i64,
    last_capabilities: String,
    last_probe_error: String,
    last_probe_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<managed_follower::Model> {
    ManagedFollower::update_many()
        .col_expr(
            managed_follower::Column::LastCapabilities,
            Expr::value(last_capabilities),
        )
        .col_expr(
            managed_follower::Column::LastProbeError,
            Expr::value(last_probe_error),
        )
        .col_expr(
            managed_follower::Column::LastProbeAt,
            Expr::value(last_probe_at),
        )
        .filter(managed_follower::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    find_by_id(db, id).await
}

/// Clears the tunnel runtime error and advances `tunnel_last_handshake_at` to
/// the given time, never moving it backwards, then returns the reloaded row.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_tunnel_success(
    db: &DatabaseConnection,
    id: i64,
    tunnel_last_handshake_at: chrono::DateTime<chrono::Utc>,
) -> Result<managed_follower::Model> {
    ManagedFollower::update_many()
        .col_expr(
            managed_follower::Column::TunnelRuntimeError,
            Expr::value(String::new()),
        )
        .filter(managed_follower::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    ManagedFollower::update_many()
        .col_expr(
            managed_follower::Column::TunnelLastHandshakeAt,
            Expr::value(Some(tunnel_last_handshake_at)),
        )
        .filter(managed_follower::Column::Id.eq(id))
        .filter(
            Condition::any()
                .add(managed_follower::Column::TunnelLastHandshakeAt.is_null())
                .add(managed_follower::Column::TunnelLastHandshakeAt.lt(tunnel_last_handshake_at)),
        )
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    find_by_id(db, id).await
}

/// Records the current tunnel runtime error detail and returns the reloaded row.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_tunnel_runtime_error(
    db: &DatabaseConnection,
    id: i64,
    tunnel_runtime_error: String,
) -> Result<managed_follower::Model> {
    ManagedFollower::update_many()
        .col_expr(
            managed_follower::Column::TunnelRuntimeError,
            Expr::value(tunnel_runtime_error),
        )
        .filter(managed_follower::Column::Id.eq(id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    find_by_id(db, id).await
}

/// Acknowledges that the follower applied the desired binding revision. The
/// update only lands when `applied_revision` is between the current applied
/// value (strictly less) and the desired revision (at least), so out-of-order
/// acknowledgements cannot move the counter backwards.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn acknowledge_binding_revision<C: ConnectionTrait>(
    db: &C,
    id: i64,
    applied_revision: i64,
) -> Result<()> {
    ManagedFollower::update_many()
        .col_expr(
            managed_follower::Column::BindingAppliedRevision,
            sea_orm::sea_query::Expr::value(applied_revision),
        )
        .filter(managed_follower::Column::Id.eq(id))
        .filter(managed_follower::Column::BindingAppliedRevision.lt(applied_revision))
        .filter(managed_follower::Column::BindingRevision.gte(applied_revision))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}
