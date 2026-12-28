//! 仓储模块：`account_profile_repo`。
//!
//! Drive 的产品账户资料行（`account_profiles`）：角色、配额、策略组、偏好、显示名与头像状态。
//! 账号身份字段由 AsterForge 的账号表拥有；这里的产品查询通过 `AccountFilter::restrict`
//! 只命中存活账号，不直接写 Forge 自有表。

use aster_drive_model::entities::account_profile::{self, Entity as AccountProfile};
use aster_drive_model::types::UserRole;
use aster_forge_auth::accounts::{AccountFilter, AccountStatus};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::InTransaction;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use std::collections::HashMap;

use crate::errors::{AsterError, Result};

/// Condition selecting only product rows whose account is live (not deleted).
fn live_profile_condition() -> Condition {
    AccountFilter::default().restrict(account_profile::Column::Id)
}

/// Loads a live account's profile by account id. Returns `None` when the
/// account has no profile row or is no longer live.
pub async fn find_by_id<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
) -> Result<Option<account_profile::Model>> {
    AccountProfile::find_by_id(account_id)
        .filter(live_profile_condition())
        .one(db)
        .await
        .map_err(AsterError::from)
}

/// Loads a live account's profile under an exclusive row lock inside the
/// caller's transaction (row locking only on PostgreSQL/MySQL; SQLite relies on
/// its single-writer semantics). Returns `None` when the account has no live
/// profile row.
pub async fn lock_by_id<C: InTransaction>(
    db: &C,
    account_id: i64,
) -> Result<Option<account_profile::Model>> {
    Ok(AccountProfile::find_by_id(account_id)
        .filter(live_profile_condition())
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Loads a profile row by account id without the live-account filter, under an
/// exclusive row lock (`FOR UPDATE` on PostgreSQL/MySQL). Only the account
/// purge uses it: the deleted account's profile row outlives the account
/// deletion until the purge's last batch, so the live filter would hide it.
pub async fn lock_for_purge<C: InTransaction>(
    db: &C,
    account_id: i64,
) -> Result<Option<account_profile::Model>> {
    Ok(AccountProfile::find_by_id(account_id)
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row))
}

/// Loads the profiles of several live accounts keyed by account id. An empty
/// id list short-circuits to an empty map; missing or deleted accounts are
/// absent from the map.
pub async fn find_by_ids<C: ConnectionTrait>(
    db: &C,
    account_ids: &[i64],
) -> Result<HashMap<i64, account_profile::Model>> {
    if account_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = AccountProfile::find()
        .filter(account_profile::Column::Id.is_in(account_ids.iter().copied()))
        .filter(live_profile_condition())
        .all(db)
        .await
        .map_err(AsterError::from)?;

    Ok(rows.into_iter().map(|row| (row.id, row)).collect())
}

/// Inserts a new account profile from the given active model.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: account_profile::ActiveModel,
) -> Result<account_profile::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Persists the given profile model's changed fields.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: account_profile::ActiveModel,
) -> Result<account_profile::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Deletes one profile row by its primary key (an unactivated account's removal).
pub async fn delete_by_id<C: ConnectionTrait>(db: &C, account_id: i64) -> Result<()> {
    AccountProfile::delete_by_id(account_id)
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Counts live accounts that have a profile row.
pub async fn count_live<C: ConnectionTrait>(db: &C) -> Result<u64> {
    AccountProfile::find()
        .filter(live_profile_condition())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts live accounts holding the given role.
pub async fn count_by_role<C: ConnectionTrait>(db: &C, role: UserRole) -> Result<u64> {
    AccountProfile::find()
        .filter(account_profile::Column::Role.eq(role))
        .filter(live_profile_condition())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts live accounts holding the given role whose account is active.
pub async fn count_active_by_role<C: ConnectionTrait>(db: &C, role: UserRole) -> Result<u64> {
    AccountProfile::find()
        .filter(account_profile::Column::Role.eq(role))
        .filter(
            AccountFilter {
                status: Some(AccountStatus::Active),
                standing: None,
                search: None,
            }
            .restrict(account_profile::Column::Id),
        )
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts live accounts holding the given role that are not assigned to any
/// policy group.
pub async fn count_unassigned_by_role<C: ConnectionTrait>(db: &C, role: UserRole) -> Result<u64> {
    AccountProfile::find()
        .filter(account_profile::Column::Role.eq(role))
        .filter(account_profile::Column::PolicyGroupId.is_null())
        .filter(live_profile_condition())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Lists the policy group assignment of every live account that has one, as
/// `(account id, policy group id)`.
pub async fn find_policy_group_assignments<C: ConnectionTrait>(db: &C) -> Result<Vec<(i64, i64)>> {
    AccountProfile::find()
        .select_only()
        .column(account_profile::Column::Id)
        .column(account_profile::Column::PolicyGroupId)
        .filter(account_profile::Column::PolicyGroupId.is_not_null())
        .filter(live_profile_condition())
        .order_by_asc(account_profile::Column::Id)
        .into_tuple::<(i64, i64)>()
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Counts the live accounts assigned to a policy group.
pub async fn count_by_policy_group<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
) -> Result<u64> {
    AccountProfile::find()
        .filter(account_profile::Column::PolicyGroupId.eq(policy_group_id))
        .filter(live_profile_condition())
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Assigns every live account without a policy group to the given group,
/// returning the updated row count.
#[expect(
    clippy::disallowed_methods,
    reason = "one bulk UPDATE of product profile rows for the policy-group default; the statement only touches account_profiles and keeps the caller transaction, matching the existing policy-group flow"
)]
pub async fn assign_policy_group_to_unassigned<C: ConnectionTrait>(
    db: &C,
    policy_group_id: i64,
    now: DateTime<Utc>,
) -> Result<u64> {
    let result = AccountProfile::update_many()
        .col_expr(
            account_profile::Column::PolicyGroupId,
            Expr::value(Some(policy_group_id)),
        )
        .col_expr(account_profile::Column::UpdatedAt, Expr::value(now))
        .filter(account_profile::Column::PolicyGroupId.is_null())
        .filter(live_profile_condition())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Moves every live account from one policy group to another, returning the
/// updated row count.
#[expect(
    clippy::disallowed_methods,
    reason = "one bulk UPDATE that moves product profile rows between policy groups; the source-group predicate is the fence and no Forge-owned row is written"
)]
pub async fn migrate_policy_group_assignments<C: ConnectionTrait>(
    db: &C,
    source_group_id: i64,
    target_group_id: i64,
    now: DateTime<Utc>,
) -> Result<u64> {
    let result = AccountProfile::update_many()
        .col_expr(
            account_profile::Column::PolicyGroupId,
            Expr::value(Some(target_group_id)),
        )
        .col_expr(account_profile::Column::UpdatedAt, Expr::value(now))
        .filter(account_profile::Column::PolicyGroupId.eq(source_group_id))
        .filter(live_profile_condition())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected)
}

/// Checks whether a live account's quota allows `needed_size` more bytes.
/// `quota = 0` means unlimited.
///
/// This is only a fast-fail pre-check: concurrent requests can both pass it;
/// the atomic guarantee lives in [`update_storage_used`].
pub async fn check_quota<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
    needed_size: i64,
) -> Result<()> {
    let profile = find_by_id(db, account_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{account_id}")))?;
    let projected_storage_used =
        profile
            .storage_used
            .checked_add(needed_size)
            .ok_or_else(|| {
                AsterError::internal_error(format!(
                    "user storage usage overflow: used {}, delta {}",
                    profile.storage_used, needed_size
                ))
            })?;
    if profile.storage_quota > 0 && projected_storage_used > profile.storage_quota {
        return Err(AsterError::storage_quota_exceeded(format!(
            "quota {}, used {}, need {}",
            profile.storage_quota, profile.storage_used, needed_size
        )));
    }
    Ok(())
}

/// Atomically updates a live account's recorded storage usage.
///
/// Positive deltas are guarded by the quota in SQL (`storage_used + delta <=
/// storage_quota`) as a compare-and-swap, so concurrent requests cannot exceed
/// the cap together.
///
/// Matches the previous behavior: quota failure returns
/// [`AsterError::storage_quota_exceeded`], a missing (or deleted) account
/// returns [`AsterError::record_not_found`].
#[expect(
    clippy::disallowed_methods,
    reason = "single-row UPDATE by the full profile primary key; the quota compare-and-swap predicate in the statement decides the winner"
)]
pub async fn update_storage_used<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
    delta: i64,
) -> Result<()> {
    let expr = if delta >= 0 {
        Expr::col(account_profile::Column::StorageUsed).add(delta)
    } else {
        let decrement_by = delta.saturating_neg();
        Expr::case(
            Expr::col(account_profile::Column::StorageUsed).lt(decrement_by),
            0,
        )
        .finally(Expr::col(account_profile::Column::StorageUsed).sub(decrement_by))
        .into()
    };

    let mut query = AccountProfile::update_many()
        .col_expr(account_profile::Column::StorageUsed, expr)
        .filter(account_profile::Column::Id.eq(account_id))
        .filter(live_profile_condition());

    if delta >= 0 {
        // 正向增量必须满足：quota=0（不限）或 used + delta <= quota
        query = query.filter(
            Condition::any()
                .add(account_profile::Column::StorageQuota.eq(0))
                .add(
                    Expr::col(account_profile::Column::StorageUsed)
                        .add(delta)
                        .lte(Expr::col(account_profile::Column::StorageQuota)),
                ),
        );
    }

    let result = query.exec(db).await.map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        if delta >= 0 {
            let profile = find_by_id(db, account_id)
                .await?
                .ok_or_else(|| AsterError::record_not_found(format!("user #{account_id}")))?;
            let projected_storage_used =
                profile.storage_used.checked_add(delta).ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "user storage usage overflow: used {}, delta {}",
                        profile.storage_used, delta
                    ))
                })?;
            if profile.storage_quota > 0 && projected_storage_used > profile.storage_quota {
                return Err(AsterError::storage_quota_exceeded(format!(
                    "quota {}, used {}, need {}",
                    profile.storage_quota, profile.storage_used, delta
                )));
            }
        }
        return Err(AsterError::record_not_found(format!("user #{account_id}")));
    }
    Ok(())
}

/// Decrements the recorded storage usage of an account's profile row during
/// its deletion purge, even though the Forge account is already marked
/// deleted. A vanished profile row is ignored: the purge is completing anyway.
#[expect(
    clippy::disallowed_methods,
    reason = "single-row UPDATE by the full profile primary key during the deleted account's purge; the deleted account is hidden from the live profile filter"
)]
pub async fn update_storage_used_for_purge<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
    delta: i64,
) -> Result<()> {
    if delta > 0 {
        return Err(AsterError::internal_error(
            "deleted account purge only releases storage usage",
        ));
    }
    let decrement_by = delta.saturating_neg();
    let expr = Expr::case(
        Expr::col(account_profile::Column::StorageUsed).lt(decrement_by),
        0,
    )
    .finally(Expr::col(account_profile::Column::StorageUsed).sub(decrement_by))
    .into();
    let result = AccountProfile::update_many()
        .col_expr(account_profile::Column::StorageUsed, expr)
        .filter(account_profile::Column::Id.eq(account_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        tracing::debug!(
            account_id,
            "deleted account profile row is already gone; skipping storage usage update"
        );
    }
    Ok(())
}

/// Overwrites a live account's recorded storage usage in bytes.
///
/// Errors with `RecordNotFound` when the account does not exist (or is
/// deleted).
#[expect(
    clippy::disallowed_methods,
    reason = "single-row UPDATE by the full profile primary key used by reconciliation"
)]
pub async fn set_storage_used<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
    value: i64,
) -> Result<()> {
    let result = AccountProfile::update_many()
        .col_expr(account_profile::Column::StorageUsed, Expr::value(value))
        .filter(account_profile::Column::Id.eq(account_id))
        .filter(live_profile_condition())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    if result.rows_affected == 0 {
        return Err(AsterError::record_not_found(format!("user #{account_id}")));
    }
    Ok(())
}

/// Locks only the quota counter before reconciliation's first consistent read.
/// An UPDATE also takes SQLite's writer lock; unlike quota charging it does not
/// reject accounts whose recorded usage already exceeds their quota.
#[expect(
    clippy::disallowed_methods,
    reason = "single-row UPDATE by the full profile primary key that takes SQLite writer / row lock before the reconciliation read"
)]
pub(crate) async fn lock_storage_used<C: ConnectionTrait>(
    db: &C,
    account_id: i64,
) -> Result<Option<i64>> {
    AccountProfile::update_many()
        .col_expr(
            account_profile::Column::StorageUsed,
            Expr::col(account_profile::Column::StorageUsed),
        )
        .filter(account_profile::Column::Id.eq(account_id))
        .filter(live_profile_condition())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    AccountProfile::find_by_id(account_id)
        .filter(live_profile_condition())
        .select_only()
        .column(account_profile::Column::StorageUsed)
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(AsterError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_model::types::AvatarSource;
    use sea_orm::{DbBackend, QueryTrait};

    fn profile_row(account_id: i64) -> account_profile::Model {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-27T00:00:00Z")
            .expect("test timestamp should parse")
            .with_timezone(&chrono::Utc);
        account_profile::Model {
            id: account_id,
            role: UserRole::User,
            storage_used: 0,
            storage_quota: 0,
            policy_group_id: None,
            created_at: now,
            updated_at: now,
            config: None,
            display_name: None,
            wopi_user_info: None,
            avatar_source: AvatarSource::None,
            avatar_key: None,
            avatar_version: 0,
        }
    }

    #[test]
    fn profile_queries_filter_live_accounts_through_forge_subquery() {
        let sql = AccountProfile::find()
            .filter(live_profile_condition())
            .build(DbBackend::Sqlite)
            .to_string();
        assert!(sql.contains(r#"FROM "account_profiles""#), "{sql}");
        assert!(sql.contains("aster_forge_auth_accounts"), "{sql}");
        assert!(sql.contains(r#""deleted_at" IS NULL"#), "{sql}");
        assert!(!sql.contains("users_search_fts"), "{sql}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test builds the storage UPDATE statement as text to inspect its quota CAS predicate and live subquery"
    )]
    fn profile_storage_update_keeps_quota_cas_and_live_subquery() {
        let sql = AccountProfile::update_many()
            .col_expr(
                account_profile::Column::StorageUsed,
                Expr::col(account_profile::Column::StorageUsed).add(1i64),
            )
            .filter(account_profile::Column::Id.eq(7))
            .filter(live_profile_condition())
            .build(DbBackend::Postgres)
            .to_string();
        assert!(
            sql.contains(r#""storage_used" = "storage_used" + 1"#),
            "{sql}"
        );
        assert!(sql.contains(r#"UPDATE "account_profiles""#), "{sql}");
        assert!(sql.contains("aster_forge_auth_accounts"), "{sql}");
    }

    /// `lock_by_id` takes the row lock through Forge's `LockingSelect` only on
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
                lock_by_id(txn, 42).await
            })
            .await
            .expect("mock lock should return the row")
            .expect("the profile row exists");
            assert_eq!(locked.id, 42);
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

    #[tokio::test]
    async fn find_by_id_returns_none_without_matching_live_profile() {
        let db = sea_orm::MockDatabase::new(DbBackend::Sqlite)
            .append_query_results([Vec::<account_profile::Model>::new()])
            .into_connection();
        let found = find_by_id(&db, 99).await.expect("lookup should succeed");
        assert!(found.is_none());
    }
}
