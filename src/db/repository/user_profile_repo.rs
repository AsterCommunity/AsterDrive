//! 仓储模块：`user_profile_repo`。

use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use std::collections::HashMap;

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::user_profile::{self, Entity as UserProfile};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
};

/// Loads a user profile by user id (the primary key). Returns `None` when the
/// user has no profile row.
pub async fn find_by_user_id<C: sea_orm::ConnectionTrait>(
    db: &C,
    user_id: i64,
) -> Result<Option<user_profile::Model>> {
    UserProfile::find_by_id(user_id)
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a profile under an exclusive row lock inside the caller's transaction
/// (row locking only on PostgreSQL/MySQL; SQLite relies on its single-writer
/// semantics). Returns `None` when the user has no profile row.
pub async fn lock_by_user_id<C: InTransaction>(
    db: &C,
    user_id: i64,
) -> Result<Option<user_profile::Model>> {
    Ok(UserProfile::find_by_id(user_id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Loads the profiles of several users keyed by user id. An empty id list
/// short-circuits to an empty map; missing profiles are absent from the map.
pub async fn find_by_user_ids(
    db: &DatabaseConnection,
    user_ids: &[i64],
) -> Result<HashMap<i64, user_profile::Model>> {
    if user_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = UserProfile::find()
        .filter(user_profile::Column::UserId.is_in(user_ids.iter().copied()))
        .all(db)
        .await
        .map_err(AsterError::from)?;

    Ok(rows.into_iter().map(|row| (row.user_id, row)).collect())
}

/// Inserts a new user profile from the given active model.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: user_profile::ActiveModel,
) -> Result<user_profile::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given profile model's changed fields.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: user_profile::ActiveModel,
) -> Result<user_profile::Model> {
    model.update(db).await.map_err(AsterError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_row(user_id: i64) -> user_profile::Model {
        let now = chrono::Utc::now();
        user_profile::Model {
            user_id,
            display_name: None,
            wopi_user_info: None,
            avatar_source: aster_drive_model::types::AvatarSource::None,
            avatar_key: None,
            avatar_version: 1,
            created_at: now,
            updated_at: now,
        }
    }

    /// `lock_by_user_id` takes the row lock through Forge's `LockingSelect` only on
    /// PostgreSQL and MySQL; SQLite has no row locks.
    #[tokio::test]
    async fn profile_lock_query_uses_for_update_only_on_supported_backends() {
        for (backend, locks) in [
            (sea_orm::DbBackend::Sqlite, false),
            (sea_orm::DbBackend::Postgres, true),
            (sea_orm::DbBackend::MySql, true),
        ] {
            let mut db =
                sea_orm::MockDatabase::new(backend).append_query_results([vec![profile_row(42)]]);
            if backend == sea_orm::DbBackend::Postgres {
                // Forge's `commit` probes a PostgreSQL transaction before COMMIT.
                db = db.append_exec_results([sea_orm::MockExecResult::default()]);
            }
            let db = db.into_connection();
            let locked = aster_forge_db::transaction::with_transaction(&db, async |txn| {
                lock_by_user_id(txn, 42).await
            })
            .await
            .expect("mock lock should return the row")
            .expect("the profile row exists");
            assert_eq!(locked.user_id, 42);
            let statements: Vec<String> = db
                .into_transaction_log()
                .iter()
                .flat_map(|transaction| transaction.statements())
                .map(|statement| statement.sql.clone())
                .collect();
            assert_eq!(
                statements.iter().any(|sql| sql.contains("FOR UPDATE")),
                locks,
                "{backend:?}: {statements:?}"
            );
        }
    }
}
