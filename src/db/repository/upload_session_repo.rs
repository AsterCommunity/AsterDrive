//! 仓储模块：`upload_session_repo`。

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use std::num::NonZeroUsize;

use crate::errors::{AsterError, Result};
use aster_drive_model::entities::upload_session::{self, Entity as UploadSession};
use aster_drive_model::types::{UploadSessionKind, UploadSessionStatus};
use aster_forge_db::lock::{Locked, LockingSelect};
use aster_forge_db::transaction::{BeginTransaction, InTransaction};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, ExprTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};

/// Finds an upload session by id.
///
/// Errors with `UploadSessionNotFound` when the session does not exist.
pub async fn find_by_id<C: ConnectionTrait>(db: &C, id: &str) -> Result<upload_session::Model> {
    UploadSession::find_by_id(id.to_string())
        .one(db)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::upload_session_not_found(format!("session {id}")))
}

/// Finds an upload session by id with an exclusive row lock on PostgreSQL and MySQL.
///
/// Other backends fall back to an unlocked read.
pub async fn lock_by_id<C: InTransaction>(db: &C, id: &str) -> Result<upload_session::Model> {
    UploadSession::find_by_id(id.to_string())
        .one_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_option()
        .map(Locked::into_row)
        .ok_or_else(|| AsterError::upload_session_not_found(format!("session {id}")))
}

/// Inserts a new upload session row.
pub async fn create<C: ConnectionTrait>(
    db: &C,
    model: upload_session::ActiveModel,
) -> Result<upload_session::Model> {
    model.insert(db).await.map_err(AsterError::from)
}

/// Inserts an upload session whose id is pre-set, treating an id conflict as idempotence.
///
/// Returns `false` when a session with the same id already exists; the model must carry
/// its id before calling.
///
/// The insert runs in its own savepoint when `db` is a transaction: a failed INSERT aborts a
/// PostgreSQL transaction, so the id lookup that tells an id conflict from any other unique
/// conflict could not run in the caller's transaction otherwise.
pub async fn try_create<C: ConnectionTrait + BeginTransaction>(
    db: &C,
    model: upload_session::ActiveModel,
) -> Result<bool> {
    let id =
        model.id.try_as_ref().cloned().ok_or_else(|| {
            AsterError::internal_error("upload session id must be set before insert")
        })?;

    let inserted = aster_forge_db::transaction::with_transaction(db, async |savepoint| {
        UploadSession::insert(model)
            .exec_without_returning(savepoint)
            .await
            .map_err(AsterError::from)
    })
    .await;
    match inserted {
        Ok(1) => Ok(true),
        Ok(rows) => Err(AsterError::internal_error(format!(
            "upload session insert affected {rows} rows"
        ))),
        Err(err)
            if err.database_error_kind()
                == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
                && upload_session_id_exists(db, &id).await? =>
        {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

async fn upload_session_id_exists<C: ConnectionTrait>(db: &C, id: &str) -> Result<bool> {
    let found = UploadSession::find_by_id(id.to_string())
        .select_only()
        .column(upload_session::Column::Id)
        .into_tuple::<String>()
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(found.is_some())
}

/// Updates an existing upload session row.
pub async fn update<C: ConnectionTrait>(
    db: &C,
    model: upload_session::ActiveModel,
) -> Result<upload_session::Model> {
    model.update(db).await.map_err(AsterError::from)
}

/// Deletes an upload session row by id.
pub async fn delete<C: ConnectionTrait>(db: &C, id: &str) -> Result<()> {
    UploadSession::delete_by_id(id.to_string())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(())
}

/// Delete a session only while it is still cancellable. Completed sessions are
/// retained for response-loss reconciliation and result replay.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_if_cancellable<C: ConnectionTrait>(db: &C, id: &str) -> Result<bool> {
    let result = UploadSession::delete_many()
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Presigned,
            UploadSessionStatus::Failed,
        ]))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Reports whether a folder still has an unexpired session in an active state.
///
/// Used to block empty-directory compensation while uploads into the folder are live.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn exists_by_folder_id<C: ConnectionTrait>(db: &C, folder_id: i64) -> Result<bool> {
    let now = chrono::Utc::now();
    Ok(UploadSession::find()
        .select_only()
        .column(upload_session::Column::Id)
        .filter(upload_session::Column::FolderId.eq(folder_id))
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Assembling,
            UploadSessionStatus::Presigned,
        ]))
        .limit(1)
        .into_tuple::<String>()
        .one(db)
        .await
        .map_err(AsterError::from)?
        .is_some())
}

/// Atomically increments a session's received chunk count while it is still `Uploading`.
///
/// Returns `false` when the session is not in `Uploading` state, which also blocks late
/// receipts after terminal transitions.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn increment_received_count_if_uploading<C: ConnectionTrait>(
    db: &C,
    id: &str,
) -> Result<bool> {
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::ReceivedCount,
            Expr::col(upload_session::Column::ReceivedCount).add(1),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Uploading))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Increments a provider relay session's received count with a CAS on the expected value.
///
/// The update applies only to a `ProviderRelayResumable` session in `Uploading` state
/// whose count still equals `expected_received_count`; returns `false` otherwise.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn advance_provider_relay_received_count<C: ConnectionTrait>(
    db: &C,
    id: &str,
    expected_received_count: i32,
) -> Result<bool> {
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::ReceivedCount,
            Expr::col(upload_session::Column::ReceivedCount).add(1),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::SessionKind.eq(UploadSessionKind::ProviderRelayResumable))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Uploading))
        .filter(upload_session::Column::ReceivedCount.eq(expected_received_count))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// Atomically completes an assembling session with the produced file id.
///
/// For provider resumable sessions the uploaded object itself becomes the file content,
/// so the temporary object key is cleared in the same update to transfer cleanup
/// authority to the file. Returns `false` when the session is not in `Assembling` state.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn complete_if_assembling<C: ConnectionTrait>(
    db: &C,
    id: &str,
    file_id: i64,
) -> Result<bool> {
    use sea_orm::ActiveEnum;

    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::Status,
            Expr::value(UploadSessionStatus::Completed.to_value()),
        )
        .col_expr(upload_session::Column::FileId, Expr::value(Some(file_id)))
        .col_expr(
            upload_session::Column::ObjectTempKey,
            sea_orm::sea_query::CaseStatement::new()
                .case(
                    Expr::col(upload_session::Column::SessionKind).is_in([
                        UploadSessionKind::ProviderDirectResumable,
                        UploadSessionKind::ProviderRelayResumable,
                    ]),
                    Expr::value(Option::<String>::None),
                )
                .finally(Expr::col(upload_session::Column::ObjectTempKey))
                .into(),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Assembling))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// 原子状态转换：只有当前状态匹配 expected 时才更新为 new_status。
/// 返回转换是否成功（false = 状态已被其他请求抢占）。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn try_transition_status<C: ConnectionTrait>(
    db: &C,
    id: &str,
    expected: UploadSessionStatus,
    new_status: UploadSessionStatus,
) -> Result<bool> {
    use sea_orm::ActiveEnum;
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::Status,
            sea_orm::sea_query::Expr::value(new_status.to_value()),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(chrono::Utc::now()),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(expected))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// 原子终止仍处于指定 active 状态的 session，并把 expiry 缩短到 cleanup 重试窗口。
///
/// upload-stage 请求可能并发执行；状态条件保证已经进入 assembling/completed/failed
/// 的 session 不会被较晚返回的错误反向覆盖。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn try_fail_with_expiration<C: ConnectionTrait>(
    db: &C,
    id: &str,
    expected: UploadSessionStatus,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    use sea_orm::ActiveEnum;
    let now = chrono::Utc::now();
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::Status,
            sea_orm::sea_query::Expr::value(UploadSessionStatus::Failed.to_value()),
        )
        .col_expr(
            upload_session::Column::ExpiresAt,
            sea_orm::sea_query::Expr::value(expires_at),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(expected))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// Atomically fail an assembling session only when its completion lease is stale.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn try_fail_with_expiration_if_lease_stale<C: ConnectionTrait>(
    db: &C,
    id: &str,
    lease_deadline: chrono::DateTime<chrono::Utc>,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    use sea_orm::ActiveEnum;
    let now = chrono::Utc::now();
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::Status,
            sea_orm::sea_query::Expr::value(UploadSessionStatus::Failed.to_value()),
        )
        .col_expr(
            upload_session::Column::ExpiresAt,
            sea_orm::sea_query::Expr::value(expires_at),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Assembling))
        .filter(upload_session::Column::UpdatedAt.lte(lease_deadline))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// 原子状态转换：只有状态匹配且 session 尚未过期时才更新。
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn try_transition_status_before_expiry<C: ConnectionTrait>(
    db: &C,
    id: &str,
    expected: UploadSessionStatus,
    new_status: UploadSessionStatus,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    use sea_orm::ActiveEnum;
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::Status,
            sea_orm::sea_query::Expr::value(new_status.to_value()),
        )
        .col_expr(
            upload_session::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(expected))
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected > 0)
}

/// Refresh the lease of an upload assembly while it is actively running.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn touch_assembling<C: ConnectionTrait>(
    db: &C,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::UpdatedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Assembling))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

/// 查找所有过期且未完成的 session
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn find_expired<C: ConnectionTrait>(db: &C) -> Result<Vec<upload_session::Model>> {
    let now = chrono::Utc::now();
    UploadSession::find()
        .filter(upload_session::Column::ExpiresAt.lt(now))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Presigned,
            UploadSessionStatus::Failed,
            UploadSessionStatus::Assembling,
        ]))
        .order_by_asc(upload_session::Column::ExpiresAt)
        .order_by_asc(upload_session::Column::Id)
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Active sessions whose remaining writes depend on a physically reserved Primary staging file.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn find_active_staged<C: ConnectionTrait>(db: &C) -> Result<Vec<upload_session::Model>> {
    let now = chrono::Utc::now();
    UploadSession::find()
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Assembling,
        ]))
        .filter(upload_session::Column::SessionKind.is_in([
            UploadSessionKind::OffsetStaging,
            UploadSessionKind::StreamStaging,
        ]))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Locks and lists every session the user created, personal and team,
/// regardless of status or expiry; the same set [`delete_all_by_user`]
/// removes. The row locks (PostgreSQL and MySQL) keep a listed session from
/// completing or disappearing until the caller's transaction ends.
pub async fn lock_all_by_user<C: InTransaction>(
    db: &C,
    user_id: i64,
) -> Result<Vec<upload_session::Model>> {
    Ok(UploadSession::find()
        .filter(upload_session::Column::UserId.eq(user_id))
        .all_for_update(db)
        .await
        .map_err(AsterError::from)?
        .into_iter()
        .map(Locked::into_row)
        .collect())
}

/// Lists all sessions bound to a team, regardless of status or expiry.
pub async fn find_by_team<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
) -> Result<Vec<upload_session::Model>> {
    UploadSession::find()
        .filter(upload_session::Column::TeamId.eq(team_id))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Lists all sessions bound to a storage policy, regardless of status or expiry.
pub async fn find_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
) -> Result<Vec<upload_session::Model>> {
    UploadSession::find()
        .filter(upload_session::Column::PolicyId.eq(policy_id))
        .all(db)
        .await
        .map_err(AsterError::from)
}

/// Counts all sessions bound to a storage policy.
pub async fn count_by_policy<C: ConnectionTrait>(db: &C, policy_id: i64) -> Result<u64> {
    UploadSession::find()
        .filter(upload_session::Column::PolicyId.eq(policy_id))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Counts unexpired sessions of a policy in an active (uploading, assembling, or
/// presigned) state.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn count_active_by_policy<C: ConnectionTrait>(db: &C, policy_id: i64) -> Result<u64> {
    let now = chrono::Utc::now();
    UploadSession::find()
        .filter(upload_session::Column::PolicyId.eq(policy_id))
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Assembling,
            UploadSessionStatus::Presigned,
        ]))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Expired/failed sessions can still own provider objects awaiting cleanup.
/// Location changes must wait for those records too, not only live uploads.
pub async fn count_unfinished_by_policy<C: ConnectionTrait>(db: &C, policy_id: i64) -> Result<u64> {
    UploadSession::find()
        .filter(upload_session::Column::PolicyId.eq(policy_id))
        .filter(upload_session::Column::Status.ne(UploadSessionStatus::Completed))
        .count(db)
        .await
        .map_err(AsterError::from)
}

/// Lists a user's unexpired, resumable sessions, newest activity first.
///
/// Covers staging sessions without provider state and provider sessions that carry
/// resumable ciphertext. `team_id` and `frontend_client_id` narrow the scope when given.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub async fn find_recoverable_by_owner<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    team_id: Option<i64>,
    frontend_client_id: Option<&str>,
    limit: u64,
) -> Result<Vec<upload_session::Model>> {
    let now = chrono::Utc::now();
    let mut query = UploadSession::find()
        .filter(upload_session::Column::UserId.eq(user_id))
        .filter(
            sea_orm::Condition::any()
                .add(upload_session::Column::SessionKind.is_not_in([
                    UploadSessionKind::ProviderDirectResumable,
                    UploadSessionKind::ProviderRelayResumable,
                ]))
                .add(upload_session::Column::ProviderSessionCiphertext.is_not_null()),
        )
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .filter(upload_session::Column::Status.is_in([
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Assembling,
            UploadSessionStatus::Presigned,
        ]))
        .order_by_desc(upload_session::Column::UpdatedAt)
        .order_by_desc(upload_session::Column::Id)
        .limit(limit);

    query = match team_id {
        Some(team_id) => query.filter(upload_session::Column::TeamId.eq(team_id)),
        None => query.filter(upload_session::Column::TeamId.is_null()),
    };

    if let Some(frontend_client_id) = frontend_client_id {
        query = query.filter(upload_session::Column::FrontendClientId.eq(frontend_client_id));
    }

    query.all(db).await.map_err(AsterError::from)
}

/// Lists the non-null temporary object keys recorded by a policy's sessions.
pub async fn list_temp_keys_by_policy<C: ConnectionTrait>(
    db: &C,
    policy_id: i64,
) -> Result<Vec<String>> {
    let keys = UploadSession::find()
        .select_only()
        .column(upload_session::Column::ObjectTempKey)
        .filter(upload_session::Column::PolicyId.eq(policy_id))
        .filter(upload_session::Column::ObjectTempKey.is_not_null())
        .into_tuple::<Option<String>>()
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(keys.into_iter().flatten().collect())
}

/// 批量删除用户的所有上传会话
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_user<C: ConnectionTrait>(db: &C, user_id: i64) -> Result<u64> {
    let res = UploadSession::delete_many()
        .filter(upload_session::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// Deletes exactly the upload sessions named by `ids`, in bind-limit sized
/// statements, returning how many rows were removed. The account purge uses it
/// after locking the rows it listed, so a session that committed meanwhile is
/// left for the next batch.
#[expect(
    clippy::disallowed_methods,
    reason = "the purge deletes only locked upload-session ids in bind-limit sized chunks"
)]
pub async fn delete_by_ids<C: ConnectionTrait>(db: &C, ids: &[String]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    const ONE_PARAMETER: NonZeroUsize = match NonZeroUsize::new(1) {
        Some(value) => value,
        None => NonZeroUsize::MIN,
    };
    let per_statement =
        aster_forge_db::bind_limit::items_per_statement(db.get_database_backend(), ONE_PARAMETER)
            .get();
    let mut removed = 0_u64;
    for chunk in ids.chunks(per_statement) {
        let res = UploadSession::delete_many()
            .filter(upload_session::Column::Id.is_in(chunk.iter().cloned()))
            .exec(db)
            .await
            .map_err(AsterError::from)?;
        removed = removed.saturating_add(res.rows_affected);
    }
    Ok(removed)
}

/// Deletes all sessions bound to a team, returning the deleted row count.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy bulk entity delete (`sea_orm::EntityTrait::delete_many`) predates the AsterForge KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn delete_all_by_team<C: ConnectionTrait>(db: &C, team_id: i64) -> Result<u64> {
    let res = UploadSession::delete_many()
        .filter(upload_session::Column::TeamId.eq(team_id))
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(res.rows_affected)
}

/// 批量查询已完成且已过期的 upload session（cursor 分页，id 升序）
pub async fn find_expired_completed_paginated<C: ConnectionTrait>(
    db: &C,
    now: chrono::DateTime<chrono::Utc>,
    after_id: Option<&str>,
    limit: u64,
) -> Result<Vec<upload_session::Model>> {
    let mut query = UploadSession::find()
        .filter(upload_session::Column::ExpiresAt.lt(now))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Completed))
        .order_by_asc(upload_session::Column::Id)
        .limit(limit);
    if let Some(last_id) = after_id {
        query = query.filter(upload_session::Column::Id.gt(last_id.to_string()));
    }
    query.all(db).await.map_err(AsterError::from)
}

/// Atomically replace protocol state only while the same live upload is still writable.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub async fn compare_exchange_provider_session<C: ConnectionTrait>(
    db: &C,
    id: &str,
    previous: &str,
    next: &str,
) -> Result<bool> {
    let now = chrono::Utc::now();
    let result = UploadSession::update_many()
        .col_expr(
            upload_session::Column::ProviderSessionCiphertext,
            Expr::value(next),
        )
        .col_expr(upload_session::Column::UpdatedAt, Expr::value(now))
        .filter(upload_session::Column::Id.eq(id))
        .filter(upload_session::Column::SessionKind.eq(UploadSessionKind::ProviderDirectResumable))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Uploading))
        .filter(upload_session::Column::ExpiresAt.gt(now))
        .filter(upload_session::Column::ProviderSessionCiphertext.eq(previous))
        .exec(db)
        .await?;
    Ok(result.rows_affected == 1)
}

/// Installs the provider resumable state onto a session created with a reserved object key.
///
/// The update applies only while the session is `Uploading`, still holds the given temp
/// key, and has no ciphertext yet; returns `false` otherwise.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) and bulk entity update (`sea_orm::EntityTrait::update_many`) predates the AsterForge Clock/KeyOrdered adoption; migrate in the owning flow"
)]
pub(crate) async fn install_reserved_provider_session<C: sea_orm::ConnectionTrait>(
    db: &C,
    upload_id: &str,
    temp_key: &str,
    ciphertext: &str,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
    let result = upload_session::Entity::update_many()
        .col_expr(
            upload_session::Column::ProviderSessionCiphertext,
            Expr::value(ciphertext),
        )
        .col_expr(upload_session::Column::ExpiresAt, Expr::value(expires_at))
        .col_expr(
            upload_session::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(upload_session::Column::Id.eq(upload_id))
        .filter(upload_session::Column::Status.eq(UploadSessionStatus::Uploading))
        .filter(upload_session::Column::ObjectTempKey.eq(temp_key))
        .filter(upload_session::Column::ProviderSessionCiphertext.is_null())
        .exec(db)
        .await
        .map_err(AsterError::from)?;
    Ok(result.rows_affected == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_db::ExecuteSql as _;
    use chrono::{Duration, Utc};
    use sea_orm::{ActiveModelTrait, ConnectOptions, Database, DbBackend, IntoActiveModel, Schema};

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy schema DDL (`sea_orm::Schema::create_table_from_entity`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
    )]
    async fn build_test_db() -> sea_orm::DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("upload session repo test DB should connect");
        db.execute_sql("PRAGMA foreign_keys = OFF")
            .await
            .expect("upload session repo test DB should disable unrelated foreign keys");
        let schema = Schema::new(DbBackend::Sqlite);
        db.execute(&schema.create_table_from_entity(upload_session::Entity))
            .await
            .expect("upload session test table should be created");
        db
    }

    /// Build an upload-session fixture with required placement bindings and the state under test.
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn session(id: &str, status: UploadSessionStatus) -> upload_session::Model {
        let now = Utc::now();
        upload_session::Model {
            id: id.to_string(),
            user_id: 7,
            team_id: None,
            frontend_client_id: Some("frontend-1".to_string()),
            filename: format!("{id}.bin"),
            mime_type: "application/octet-stream".to_string(),
            total_size: 10,
            chunk_size: 5,
            total_chunks: 2,
            received_count: 0,
            folder_id: None,
            policy_id: 1,
            placement_profile_id: 1,
            placement_rule_id: None,
            placement_revision: 1,
            placement_execution_preference: "automatic".to_string(),
            status,
            session_kind: UploadSessionKind::OffsetStaging,
            object_temp_key: None,
            object_multipart_id: None,
            provider_session_ciphertext: None,
            file_id: None,
            created_at: now,
            expires_at: now + Duration::hours(1),
            updated_at: now,
        }
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn browser_protocol_state_cas_rejects_replay_terminal_expired_and_deleted_sessions() {
        let db = build_test_db().await;
        let mut row = session("browser", UploadSessionStatus::Uploading);
        row.session_kind = UploadSessionKind::ProviderDirectResumable;
        row.provider_session_ciphertext = Some("revision-zero".into());
        row.into_active_model().insert(&db).await.unwrap();
        let (a, b) = tokio::join!(
            compare_exchange_provider_session(&db, "browser", "revision-zero", "revision-one"),
            compare_exchange_provider_session(&db, "browser", "revision-zero", "revision-two"),
        );
        assert_ne!(
            a.unwrap(),
            b.unwrap(),
            "exactly one concurrent update may win"
        );
        let current = find_by_id(&db, "browser")
            .await
            .unwrap()
            .provider_session_ciphertext
            .unwrap();
        assert!(
            !compare_exchange_provider_session(&db, "browser", "revision-zero", "replayed")
                .await
                .unwrap()
        );
        let mut active = find_by_id(&db, "browser")
            .await
            .unwrap()
            .into_active_model();
        active.status = sea_orm::Set(UploadSessionStatus::Completed);
        active.update(&db).await.unwrap();
        assert!(
            !compare_exchange_provider_session(&db, "browser", &current, "after-complete")
                .await
                .unwrap()
        );
        let mut active = find_by_id(&db, "browser")
            .await
            .unwrap()
            .into_active_model();
        active.status = sea_orm::Set(UploadSessionStatus::Uploading);
        active.expires_at = sea_orm::Set(Utc::now() - Duration::seconds(1));
        active.update(&db).await.unwrap();
        assert!(
            !compare_exchange_provider_session(&db, "browser", &current, "expired")
                .await
                .unwrap()
        );
        delete(&db, "browser").await.unwrap();
        assert!(
            !compare_exchange_provider_session(&db, "browser", &current, "cancelled")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn fail_with_expiration_hides_active_session_and_blocks_late_receipts() {
        for initial_status in [
            UploadSessionStatus::Uploading,
            UploadSessionStatus::Presigned,
        ] {
            let db = build_test_db().await;
            let model = session("terminal", initial_status);
            model
                .clone()
                .into_active_model()
                .insert(&db)
                .await
                .expect("active upload session should insert");

            let recoverable = find_recoverable_by_owner(
                &db,
                model.user_id,
                None,
                model.frontend_client_id.as_deref(),
                10,
            )
            .await
            .expect("active session lookup should succeed");
            assert_eq!(recoverable.len(), 1);

            let short_expiry = Utc::now() + Duration::seconds(15);
            assert!(
                try_fail_with_expiration(&db, &model.id, initial_status, short_expiry)
                    .await
                    .expect("terminal transition should execute")
            );

            let failed = find_by_id(&db, &model.id)
                .await
                .expect("failed session should remain available for cleanup");
            assert_eq!(failed.status, UploadSessionStatus::Failed);
            assert_eq!(failed.expires_at, short_expiry);
            assert!(
                find_recoverable_by_owner(
                    &db,
                    model.user_id,
                    None,
                    model.frontend_client_id.as_deref(),
                    10,
                )
                .await
                .expect("recoverable lookup should succeed")
                .is_empty()
            );
            assert!(
                !increment_received_count_if_uploading(&db, &model.id)
                    .await
                    .expect("late receipt guard should execute")
            );
            assert_eq!(find_by_id(&db, &model.id).await.unwrap().received_count, 0);
        }
    }

    #[tokio::test]
    async fn delete_if_cancellable_preserves_completed_sessions() {
        let db = build_test_db().await;
        let completed = session("completed", UploadSessionStatus::Completed);
        completed
            .clone()
            .into_active_model()
            .insert(&db)
            .await
            .unwrap();
        let uploading = session("uploading", UploadSessionStatus::Uploading);
        uploading
            .clone()
            .into_active_model()
            .insert(&db)
            .await
            .unwrap();

        assert!(!delete_if_cancellable(&db, "completed").await.unwrap());
        assert!(delete_if_cancellable(&db, "uploading").await.unwrap());
        assert!(find_by_id(&db, "completed").await.is_ok());
        assert!(find_by_id(&db, "uploading").await.is_err());
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn exists_by_folder_id_ignores_completed_sessions_but_keeps_active_ones() {
        let db = build_test_db().await;
        let mut active = session("folder-active", UploadSessionStatus::Uploading);
        active.folder_id = Some(42);
        active.into_active_model().insert(&db).await.unwrap();
        assert!(exists_by_folder_id(&db, 42).await.unwrap());

        let mut expired = session("folder-expired", UploadSessionStatus::Assembling);
        expired.folder_id = Some(44);
        expired.expires_at = Utc::now() - Duration::seconds(1);
        expired.into_active_model().insert(&db).await.unwrap();
        assert!(
            !exists_by_folder_id(&db, 44).await.unwrap(),
            "expired sessions must not prevent empty-directory compensation"
        );

        let mut completed = session("folder-completed", UploadSessionStatus::Completed);
        completed.folder_id = Some(43);
        completed.into_active_model().insert(&db).await.unwrap();
        assert!(!exists_by_folder_id(&db, 43).await.unwrap());
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn fail_with_expiration_does_not_overwrite_a_concurrent_state_change() {
        let db = build_test_db().await;
        let model = session("assembling", UploadSessionStatus::Assembling);
        model
            .clone()
            .into_active_model()
            .insert(&db)
            .await
            .expect("assembling session should insert");
        let original_expiry = model.expires_at;

        assert!(
            !try_fail_with_expiration(
                &db,
                &model.id,
                UploadSessionStatus::Uploading,
                Utc::now() + Duration::seconds(15),
            )
            .await
            .expect("stale terminal transition should execute")
        );

        let unchanged = find_by_id(&db, &model.id).await.unwrap();
        assert_eq!(unchanged.status, UploadSessionStatus::Assembling);
        assert_eq!(unchanged.expires_at, original_expiry);
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn provider_completion_transfers_object_cleanup_authority_atomically() {
        let db = build_test_db().await;
        for kind in [
            UploadSessionKind::ProviderDirectResumable,
            UploadSessionKind::ProviderRelayResumable,
        ] {
            let id = format!("transfer-{}", kind.as_str());
            let mut row = session(&id, UploadSessionStatus::Assembling);
            row.session_kind = kind;
            row.object_temp_key = Some("files/permanent-provider-object".into());
            row.provider_session_ciphertext = Some("encrypted-protocol-state".into());
            row.into_active_model().insert(&db).await.unwrap();
            let txn = aster_forge_db::transaction::begin_write(&db).await.unwrap();
            assert!(complete_if_assembling(&txn, &id, 123).await.unwrap());
            assert!(
                find_by_id(&txn, &id)
                    .await
                    .unwrap()
                    .object_temp_key
                    .is_none()
            );
            txn.rollback().await.unwrap();
            let rolled_back = find_by_id(&db, &id).await.unwrap();
            assert_eq!(rolled_back.status, UploadSessionStatus::Assembling);
            assert!(rolled_back.object_temp_key.is_some());
            assert!(complete_if_assembling(&db, &id, 123).await.unwrap());
            let completed = find_by_id(&db, &id).await.unwrap();
            assert_eq!(completed.status, UploadSessionStatus::Completed);
            assert_eq!(completed.file_id, Some(123));
            assert!(completed.object_temp_key.is_none());
            assert!(
                !try_fail_with_expiration(&db, &id, UploadSessionStatus::Assembling, Utc::now())
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn fail_with_expiration_does_not_overwrite_completed_assembly() {
        let db = build_test_db().await;
        let model = session("assembly-race", UploadSessionStatus::Assembling);
        model
            .clone()
            .into_active_model()
            .insert(&db)
            .await
            .expect("assembling session should insert");
        assert!(complete_if_assembling(&db, &model.id, 99).await.unwrap());

        assert!(
            !try_fail_with_expiration(
                &db,
                &model.id,
                UploadSessionStatus::Assembling,
                Utc::now() + Duration::seconds(15),
            )
            .await
            .unwrap(),
            "cancellation CAS must lose to completed finalization"
        );
        let completed = find_by_id(&db, &model.id).await.unwrap();
        assert_eq!(completed.status, UploadSessionStatus::Completed);
        assert_eq!(completed.file_id, Some(99));
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn stale_assembly_failure_requires_lease_timestamp_match() {
        let db = build_test_db().await;
        let mut model = session("lease-race", UploadSessionStatus::Assembling);
        model.updated_at = Utc::now();
        model.clone().into_active_model().insert(&db).await.unwrap();

        let lease_deadline = model.updated_at - Duration::seconds(1);
        assert!(touch_assembling(&db, &model.id, Utc::now()).await.unwrap());

        assert!(
            !try_fail_with_expiration_if_lease_stale(
                &db,
                &model.id,
                lease_deadline,
                Utc::now() + Duration::seconds(15),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            find_by_id(&db, &model.id).await.unwrap().status,
            UploadSessionStatus::Assembling
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn cancellation_cas_wins_before_completion_commit_and_blocks_late_finalize() {
        let db = build_test_db().await;
        let model = session("multipart-cancel-race", UploadSessionStatus::Assembling);
        model.clone().into_active_model().insert(&db).await.unwrap();

        let remote_started = std::sync::Arc::new(tokio::sync::Notify::new());
        let remote_release = std::sync::Arc::new(tokio::sync::Notify::new());
        let completion_db = db.clone();
        let completion_id = model.id.clone();
        let started = remote_started.clone();
        let release = remote_release.clone();
        let completion = tokio::spawn(async move {
            started.notify_one();
            release.notified().await;
            complete_if_assembling(&completion_db, &completion_id, 123)
                .await
                .unwrap()
        });

        remote_started.notified().await;
        assert!(
            try_fail_with_expiration(
                &db,
                &model.id,
                UploadSessionStatus::Assembling,
                Utc::now() + Duration::seconds(60),
            )
            .await
            .unwrap(),
            "cancel should claim the assembling session before completion commit"
        );
        remote_release.notify_one();
        assert!(!completion.await.unwrap());

        let canceled = find_by_id(&db, &model.id).await.unwrap();
        assert_eq!(canceled.status, UploadSessionStatus::Failed);
        assert_eq!(canceled.file_id, None);
    }
}
