//! 上传服务子模块：`scope`。

use crate::db::repository::upload_session_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::upload_session;
use sea_orm::ConnectionTrait;

pub(crate) fn personal_scope(user_id: i64) -> WorkspaceStorageScope {
    WorkspaceStorageScope::Personal { user_id }
}

pub(crate) fn team_scope(team_id: i64, actor_user_id: i64) -> WorkspaceStorageScope {
    WorkspaceStorageScope::Team {
        team_id,
        actor_user_id,
    }
}

fn ensure_personal_upload_session_scope(session: &upload_session::Model) -> Result<()> {
    if session.team_id.is_some() {
        return Err(AsterError::auth_forbidden(
            "upload session belongs to a team workspace",
        ));
    }
    Ok(())
}

fn ensure_team_upload_session_scope(session: &upload_session::Model, team_id: i64) -> Result<()> {
    if session.team_id != Some(team_id) {
        return Err(AsterError::auth_forbidden(
            "upload session is outside team workspace",
        ));
    }
    Ok(())
}

/// Load and validate session ownership using the caller's explicit database connection.
/// Read-only snapshots use the reader; coordination, cancellation and publication
/// use the writer so stale data cannot decide a state transition.
pub(crate) async fn load_upload_session<C: ConnectionTrait>(
    state: &PrimaryAppState,
    db: &C,
    scope: WorkspaceStorageScope,
    upload_id: &str,
) -> Result<upload_session::Model> {
    let session = upload_session_repo::find_by_id(db, upload_id).await?;
    // 上传 session 始终绑定发起人：complete/cancel 只能由原作者操作。
    // 多写入者会打破分片顺序校验、blob 去重、配额扣减等单写入语义——
    // 即使团队成员之间也不共享 session。团队 scope 额外再校验成员身份，
    // 防止跨团队劫持。
    //
    // 发起人掉线后的残留资源（chunk 临时文件 / S3 temp 对象 / session DB 行）
    // 由 `cleanup_expired`（expires_at 到期，默认 24h）兜底。注意 storage_used
    // 配额并不会在 init 时预占——只在 complete 时写入，所以这里不会泄漏配额。
    crate::ownership::verify_owner(session.user_id, scope.actor_user_id(), "upload session")?;
    // Session 记录可以按调用者的一致性选择读取；授权资格必须来自 writer，
    // 不能因为进度 GET 使用 reader 而重新引入撤权副本窗口。
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        state.forge_stores.clock.as_ref(),
    )
    .await?;
    match scope.team_id() {
        Some(team_id) => ensure_team_upload_session_scope(&session, team_id)?,
        None => ensure_personal_upload_session_scope(&session)?,
    }
    Ok(session)
}
