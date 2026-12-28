//! 仓储模块：`lock_namespace_repo`。

use aster_forge_db::clock::TxnClock;
use aster_forge_db::lock::{Locked, LockingSelect, insert_locked, touch_one_for_update};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, TimeDelta, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, IntoActiveModel,
    QueryFilter, Set,
};

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::resource_lock_namespace;
use aster_drive_model::types::LockWorkspaceType;

/// Creates the workspace's lock namespace row when missing, then loads it
/// under an exclusive row lock for the caller's transaction. A created row is
/// dated from the clock after its insert took the row lock; an existing row
/// keeps its original timestamps. Errors if the row vanishes in between.
pub async fn ensure_and_lock<C: InTransaction>(
    db: &C,
    workspace_type: LockWorkspaceType,
    workspace_id: i64,
    clock: &TxnClock,
) -> Result<resource_lock_namespace::Model> {
    let inserted = insert_locked(
        db,
        resource_lock_namespace::ActiveModel {
            workspace_type: Set(workspace_type),
            workspace_id: Set(workspace_id),
            generation: Set(0),
            created_at: Set(DateTime::UNIX_EPOCH),
            updated_at: Set(DateTime::UNIX_EPOCH),
            ..Default::default()
        },
    )
    .await
    .map_err(AsterError::from)?;
    if let Some(inserted) = inserted {
        inserted
            .stamp(
                clock,
                [
                    (
                        resource_lock_namespace::Column::CreatedAt,
                        TimeDelta::zero(),
                    ),
                    (
                        resource_lock_namespace::Column::UpdatedAt,
                        TimeDelta::zero(),
                    ),
                ],
            )
            .await
            .map_err(|error| match error {
                aster_forge_db::lock::StampError::Clock(problem) => AsterError::from(problem),
                aster_forge_db::lock::StampError::Database(error) => AsterError::from(error),
                aster_forge_db::lock::StampError::RowGone => AsterError::internal_error(
                    "resource lock namespace disappeared before its stamp",
                ),
            })?;
    }

    resource_lock_namespace::Entity::find()
        .filter(resource_lock_namespace::Column::WorkspaceType.eq(workspace_type))
        .filter(resource_lock_namespace::Column::WorkspaceId.eq(workspace_id))
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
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
pub async fn lock_by_id<C: InTransaction>(
    db: &C,
    namespace_id: i64,
) -> Result<resource_lock_namespace::Model> {
    let filter = Condition::all().add(resource_lock_namespace::Column::Id.eq(namespace_id));
    touch_one_for_update::<resource_lock_namespace::Entity>(
        db,
        filter,
        resource_lock_namespace::Column::Generation,
    )
    .await
    .map_err(AsterError::from)?
    .into_option()
    .map(Locked::into_row)
    .ok_or_else(|| AsterError::record_not_found("resource lock namespace"))
}

/// Bumps the namespace's generation counter (overflow is an internal error)
/// and refreshes `updated_at`; a changed generation invalidates cached lock
/// holders that read the old value.
pub async fn increment_generation<C: ConnectionTrait>(
    db: &C,
    namespace: resource_lock_namespace::Model,
    now: chrono::DateTime<Utc>,
) -> Result<resource_lock_namespace::Model> {
    let generation = namespace
        .generation
        .checked_add(1)
        .ok_or_else(|| AsterError::internal_error("resource lock generation overflow"))?;
    let mut active = namespace.into_active_model();
    active.generation = Set(generation);
    active.updated_at = Set(now);
    active.update(db).await.map_err(AsterError::from)
}

/// Removes a workspace's namespace row, returning the number of deleted rows
/// (0 when the workspace had none).
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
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
    use sea_orm::{DbBackend, EntityTrait, QueryTrait, Set};

    use super::*;

    #[test]
    fn ensure_namespace_insert_uses_valid_mysql_conflict_syntax() {
        let now = crate::test_support::test_now();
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
