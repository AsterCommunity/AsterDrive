use aster_forge_db::transaction::InTransaction;
use chrono::Utc;
use sea_orm::{ConnectionTrait, DbBackend};
use std::time::Instant;

use crate::api::api_error_code::ApiErrorCode;
use crate::db::repository::{file_repo, upload_session_repo};
use crate::errors::{Result, upload_assembly_error_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::events::storage_change;
use crate::services::workspace::scope::WorkspaceStorageScope;
use aster_drive_model::entities::{file, file_blob, upload_session};

use super::file_record::{CreateFileFromBlobParams, NewFileNameMode, create_file_from_blob};
use super::quota::update_storage_used;
use crate::services::files::upload::upload_status_conflict;
use crate::services::workspace::scope::{
    WorkspaceAccessConstraints, WorkspaceOperation, authorize_workspace_mutation_on,
};

pub(crate) async fn finalize_upload_session_blob_with_actor_username<C: InTransaction>(
    db: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    session: &upload_session::Model,
    blob: &file_blob::Model,
    now: chrono::DateTime<Utc>,
    actor_username: Option<&str>,
) -> Result<file::Model> {
    // “最终完成一个 upload session”在数据库侧必须保持固定顺序：
    // 先建文件，再记配额，最后把 session 状态切到 completed。
    // 这样调用方只要看到 completed，就能推定文件记录已经可见且额度已落账。
    let scope = scope_from_session(session);
    let started_at = Instant::now();
    // Session 归属只定位上传意图，不是永久授权。成员离开团队后，旧 session
    // 不能继续发布；父集合锁也必须在最终写入事务中满足。
    let access = authorize_workspace_mutation_on(
        db,
        scope,
        WorkspaceOperation::CreateFile,
        &WorkspaceAccessConstraints::default(),
    )
    .await?;
    let creation = access
        .for_file_creation(
            session.folder_id,
            &crate::services::files::lock::SubmittedLockCredentials::none(),
        )
        .await?;
    let created = Box::pin(create_file_from_blob(CreateFileFromBlobParams {
        creation: &creation,
        accounts,
        activity_source: crate::services::workspace::activity::ActivitySource::Rest,
        creation_action: aster_drive_model::types::AuditAction::FileUpload,
        filename: &session.filename,
        blob,
        now,
        name_mode: NewFileNameMode::ResolveUnique,
        actor_username,
        mime_type: None,
    }))
    .await?;
    let create_elapsed_ms = started_at.elapsed().as_millis();

    let quota_started_at = Instant::now();
    update_storage_used(db, scope, blob.size).await?;
    let quota_elapsed_ms = quota_started_at.elapsed().as_millis();

    let complete_started_at = Instant::now();
    mark_upload_session_completed(db, &session.id, created.id, now).await?;
    let complete_elapsed_ms = complete_started_at.elapsed().as_millis();
    tracing::debug!(
        upload_id = %session.id,
        file_id = created.id,
        blob_id = blob.id,
        size = blob.size,
        create_elapsed_ms,
        quota_elapsed_ms,
        complete_elapsed_ms,
        total_elapsed_ms = started_at.elapsed().as_millis(),
        "finalized upload session blob"
    );
    Ok(created)
}

pub(crate) struct FinalizeUploadSessionFileParams<'a> {
    pub session: &'a upload_session::Model,
    pub file_hash: &'a str,
    pub size: i64,
    pub policy_id: i64,
    pub storage_path: &'a str,
    pub now: chrono::DateTime<Utc>,
    pub actor_username: Option<&'a str>,
}

pub(crate) async fn finalize_upload_session_file(
    state: &PrimaryAppState,
    params: FinalizeUploadSessionFileParams<'_>,
) -> Result<file::Model> {
    aster_drive_metrics::observe_upload_phase(
        state.metrics().clone(),
        params.session.session_kind.as_str(),
        aster_drive_metrics::UploadPhase::Finalize,
        Box::pin(finalize_upload_session_file_impl(state, params)),
    )
    .await
}

async fn finalize_upload_session_file_impl(
    state: &PrimaryAppState,
    params: FinalizeUploadSessionFileParams<'_>,
) -> Result<file::Model> {
    let FinalizeUploadSessionFileParams {
        session,
        file_hash,
        size,
        policy_id,
        storage_path,
        now,
        actor_username,
    } = params;
    let scope = scope_from_session(session);
    let retry_on_mysql_deadlock = state.writer_db().get_database_backend() == DbBackend::MySql;
    let fresh_effects = StorageCommitEffects::new(state);
    let transaction_session = session.clone();
    let transaction_file_hash = file_hash.to_owned();
    let transaction_storage_path = storage_path.to_owned();
    let transaction_actor_username = actor_username.map(str::to_owned);
    let created = Box::pin(
        aster_forge_db::transaction::with_transaction_effects_retrying(
            state.writer_db(),
            &aster_forge_db::retry::RetryConfig::deadlock(),
            move || fresh_effects.clone(),
            |attempt| {
                let txn = attempt.txn;
                let effects = attempt.effects;
                let session = transaction_session.clone();
                let file_hash = transaction_file_hash.clone();
                let storage_path = transaction_storage_path.clone();
                let actor_username = transaction_actor_username.clone();
                Box::pin(async move {
                    let session = &session;
                    let file_hash = file_hash.as_str();
                    let storage_path = storage_path.as_str();
                    let actor_username = actor_username.as_deref();
                    // Namespace/权限 guard 必须先于 quota/blob 行，所有发布入口顺序一致。
                    authorize_workspace_mutation_on(
                        txn,
                        scope,
                        WorkspaceOperation::CreateFile,
                        &WorkspaceAccessConstraints::default(),
                    )
                    .await?;
                    super::quota::lock_storage_usage(txn, scope).await?;
                    let blob = file_repo::find_or_create_blob(
                        txn,
                        file_hash,
                        size,
                        policy_id,
                        storage_path,
                        now,
                    )
                    .await?;
                    let created = Box::pin(finalize_upload_session_blob_with_actor_username(
                        txn,
                        state.account_store(),
                        session,
                        &blob.model,
                        now,
                        actor_username,
                    ))
                    .await?;
                    effects.publish_storage_change(
                        storage_change::StorageChangeEvent::new(
                            storage_change::StorageChangeKind::FileCreated,
                            scope,
                            vec![created.id],
                            vec![],
                            vec![created.folder_id],
                        )
                        .with_storage_delta(size),
                    );
                    Ok::<_, crate::errors::AsterError>(created)
                })
            },
            move |error: &crate::errors::AsterError| {
                retry_on_mysql_deadlock
                    && error.database_error_kind()
                        == Some(aster_forge_db::DatabaseErrorKind::Deadlock)
            },
        ),
    )
    .await?;
    Ok(created)
}

async fn mark_upload_session_completed<C: ConnectionTrait>(
    db: &C,
    session_id: &str,
    file_id: i64,
    now: chrono::DateTime<Utc>,
) -> Result<()> {
    if upload_session_repo::complete_if_assembling(db, session_id, file_id, now).await? {
        return Ok(());
    }

    let session_fresh = upload_session_repo::find_by_id(db, session_id).await?;
    if session_fresh.status == aster_drive_model::types::UploadSessionStatus::Failed {
        return Err(upload_assembly_error_with_code(
            ApiErrorCode::UploadPreviousFailure,
            "upload was canceled during assembly",
        ));
    }

    Err(upload_status_conflict(
        session_fresh.status,
        aster_drive_model::types::UploadSessionStatus::Assembling,
    ))
}

fn scope_from_session(session: &upload_session::Model) -> WorkspaceStorageScope {
    // upload session 已经把“文件最终归属到个人还是团队”持久化下来了，
    // 因此最终装配阶段不需要再回看 route 层上下文。
    match session.team_id {
        Some(team_id) => WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: session.user_id,
        },
        None => WorkspaceStorageScope::Personal {
            user_id: session.user_id,
        },
    }
}
