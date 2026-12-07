//! 仓储模块：`lock_namespace_repo`。

use aster_forge_db::lock::LockingSelect;
use aster_forge_utils::time::{Clock as _, SystemClock};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, IntoActiveModel,
    QueryFilter, Set,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::resource_lock_namespace;
use aster_drive_model::types::LockWorkspaceType;

/// Creates the workspace's lock namespace row when missing (insert-on-conflict
/// is a no-op), then loads it under an exclusive row lock for the caller's
/// transaction. Errors if the row vanishes in between.
pub async fn ensure_and_lock<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    workspace_type: LockWorkspaceType,
    workspace_id: i64,
) -> Result<resource_lock_namespace::Model> {
    // Wall clock: informational stamp; no decision reads it.
    let now = SystemClock.now();
    resource_lock_namespace::Entity::insert(resource_lock_namespace::ActiveModel {
        workspace_type: Set(workspace_type),
        workspace_id: Set(workspace_id),
        generation: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    })
    .on_conflict_do_nothing_on([
        resource_lock_namespace::Column::WorkspaceType,
        resource_lock_namespace::Column::WorkspaceId,
    ])
    .exec_without_returning(db)
    .await
    .map_err(AsterError::from)?;

    resource_lock_namespace::Entity::find()
        .filter(resource_lock_namespace::Column::WorkspaceType.eq(workspace_type))
        .filter(resource_lock_namespace::Column::WorkspaceId.eq(workspace_id))
        .one_for_update(db)
        .await
        .map(|locked| {
            locked
                .into_option()
                .map(aster_forge_db::lock::Locked::into_row)
        })
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::internal_error("resource lock namespace disappeared"))
}

/// Loads a lock namespace by id without locking. Returns `None` when absent.
pub async fn find_by_id<C: ConnectionTrait>(
    db: &C,
    namespace_id: i64,
) -> Result<Option<resource_lock_namespace::Model>> {
    resource_lock_namespace::Entity::find_by_id(namespace_id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a workspace's namespace row without locking. Returns `None` when the
/// workspace has no namespace yet.
pub async fn find_by_workspace<C: ConnectionTrait>(
    db: &C,
    workspace_type: LockWorkspaceType,
    workspace_id: i64,
) -> Result<Option<resource_lock_namespace::Model>> {
    resource_lock_namespace::Entity::find()
        .filter(resource_lock_namespace::Column::WorkspaceType.eq(workspace_type))
        .filter(resource_lock_namespace::Column::WorkspaceId.eq(workspace_id))
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a namespace under an exclusive row lock inside the caller's
/// transaction. On SQLite a no-op update first takes the writer reservation
/// before the snapshot read, avoiding a deferred read-to-write upgrade race.
/// Returns `record_not_found` when absent.
pub async fn lock_by_id<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    namespace_id: i64,
) -> Result<resource_lock_namespace::Model> {
    if db.get_database_backend() == DbBackend::Sqlite {
        resource_lock_namespace::Entity::update_many()
            .col_expr(
                resource_lock_namespace::Column::Generation,
                sea_orm::sea_query::Expr::col(resource_lock_namespace::Column::Generation),
            )
            .filter(resource_lock_namespace::Column::Id.eq(namespace_id))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
    }
    resource_lock_namespace::Entity::find_by_id(namespace_id)
        .one_for_update(db)
        .await
        .map(|locked| {
            locked
                .into_option()
                .map(aster_forge_db::lock::Locked::into_row)
        })
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found("resource lock namespace"))
}

/// Bumps the namespace's generation counter (overflow is an internal error)
/// and refreshes `updated_at`; a changed generation invalidates cached lock
/// holders that read the old value.
pub async fn increment_generation<C: ConnectionTrait>(
    db: &C,
    namespace: resource_lock_namespace::Model,
) -> Result<resource_lock_namespace::Model> {
    let generation = namespace
        .generation
        .checked_add(1)
        .ok_or_else(|| AsterError::internal_error("resource lock generation overflow"))?;
    let mut active = namespace.into_active_model();
    active.generation = Set(generation);
    // Wall clock: informational stamp; no decision reads it.
    active.updated_at = Set(SystemClock.now());
    active.update(db).await.map_err(AsterError::from)
}

/// Removes a workspace's namespace row, returning the number of deleted rows
/// (0 when the workspace had none).
pub async fn delete_by_workspace<C: ConnectionTrait>(
    db: &C,
    workspace_type: LockWorkspaceType,
    workspace_id: i64,
) -> Result<u64> {
    let result = resource_lock_namespace::Entity::delete_many()
        .filter(resource_lock_namespace::Column::WorkspaceType.eq(workspace_type))
        .filter(resource_lock_namespace::Column::WorkspaceId.eq(workspace_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

#[cfg(test)]
mod tests {
    use aster_forge_utils::time::{Clock as _, SystemClock};
    use chrono::Utc;
    use sea_orm::{DbBackend, EntityTrait, QueryTrait, Set};

    use super::*;

    #[test]
    fn ensure_namespace_insert_uses_valid_mysql_conflict_syntax() {
        let now = SystemClock.now();
        let sql = resource_lock_namespace::Entity::insert(resource_lock_namespace::ActiveModel {
            workspace_type: Set(LockWorkspaceType::Personal),
            workspace_id: Set(42),
            generation: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        })
        .on_conflict_do_nothing_on([
            resource_lock_namespace::Column::WorkspaceType,
            resource_lock_namespace::Column::WorkspaceId,
        ])
        .build(DbBackend::MySql)
        .to_string();

        assert!(sql.contains("ON DUPLICATE KEY UPDATE `id` = `id`"), "{sql}");
        assert!(!sql.contains("ON DUPLICATE KEY IGNORE"), "{sql}");
    }
}
