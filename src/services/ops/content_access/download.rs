use super::{AccessEvidence, denied, persist, record, require_target, types::*};
use crate::services::workspace::scope::{
    AdminContentOperation, authorize_admin_actor, authorize_admin_content_access,
};
use crate::{
    api::{
        api_error_code::ApiErrorCode,
        dto::files::{
            FileResourceDeliveryMode, FileResourceHandleRequest, FileResourcePurpose,
            FileResourceRepresentation,
        },
    },
    db::repository::{file_repo, revision_repo},
    errors::{AsterError, Result},
    runtime::PrimaryAppState,
    services::{
        auth::local::Claims, files::file, ops::audit, workspace::scope::ensure_file_resource_scope,
    },
};
use actix_web::http::header::HeaderValue;
use aster_drive_model::entities::{file as file_model, file_blob, file_revision};

/// The file, revision and content must be selected from a single writer snapshot.
async fn snapshot(
    state: &PrimaryAppState,
    file_id: i64,
    revision_id: Option<i64>,
) -> Result<(file_model::Model, file_blob::Model, file_revision::Model)> {
    if revision_id.is_none() {
        return file::load_current_download_snapshot(state, file_id).await;
    }
    aster_forge_db::transaction::with_read_snapshot(state.writer_db(), async |txn| {
        let mut file = file_repo::find_by_id(txn, file_id).await?;
        let revision = revision_repo::find_by_id_for_file(
            txn,
            file_id,
            revision_id.ok_or_else(|| AsterError::file_not_found("revision unavailable"))?,
        )
        .await?
        .filter(|r| r.purged_at.is_none())
        .ok_or_else(|| AsterError::file_not_found("revision unavailable"))?;
        let blob = file_repo::find_blob_by_id(
            txn,
            revision
                .blob_id
                .ok_or_else(|| AsterError::file_not_found("revision content unavailable"))?,
        )
        .await?;
        if blob.size != revision.logical_size {
            return Err(AsterError::internal_error("revision content size mismatch"));
        }
        file.blob_id = blob.id;
        file.size = revision.logical_size;
        if let Some(mime_type) = &revision.mime_type {
            file.mime_type = mime_type.clone();
        }
        Ok((file, blob, revision))
    })
    .await
}

/// Initializes an administrator download of a file or specific revision.
///
/// Authorizes the actor (plus an optional workspace grant), derives the access
/// scope, prepares a short-lived direct URL and records the audit outcome.
/// Failed preparations still persist a `failed` audit entry before returning.
pub async fn init_download(
    state: &PrimaryAppState,
    claims: &Claims,
    ctx: &audit::AuditContext,
    file_id: i64,
    request: &AdminDownloadInitRequest,
) -> Result<AdminDownloadInfo> {
    authorize_admin_actor(state, claims, AdminContentOperation::Download).await?;
    let inspection = match &request.access_id {
        Some(access_id) => Some(
            authorize_admin_content_access(
                state,
                claims,
                access_id,
                AdminContentOperation::Download,
            )
            .await?
            .workspace()?
            .clone(),
        ),
        None => None,
    };
    let scope = match &inspection {
        Some(inspection) => inspection.scope,
        None => {
            let file = file_repo::find_by_id(state.writer_db(), file_id).await?;
            match (file.team_id, file.owner_user_id) {
                (Some(team_id), _) => AccessScope {
                    scope_kind: AdminScopeKind::Team,
                    target_id: team_id,
                },
                (None, Some(user_id)) => AccessScope {
                    scope_kind: AdminScopeKind::Personal,
                    target_id: user_id,
                },
                _ => return Err(denied(ApiErrorCode::AdminContentTargetUnavailable)),
            }
        }
    };
    let action = if request.revision_id.is_some() {
        audit::AuditAction::AdminRevisionDownload
    } else {
        audit::AuditAction::AdminFileDownload
    };
    let result = prepare(
        state,
        claims,
        ctx,
        &scope,
        inspection.as_ref(),
        action,
        (file_id, request.revision_id),
    )
    .await;
    if result.is_err() {
        file::record_download_failure_metric(state, "admin");
        let txn = aster_forge_db::transaction::begin(state.writer_db()).await?;
        record(
            &state.forge_stores.audit_logs,
            &txn,
            ctx,
            AccessEvidence {
                scope: &scope,
                inspection: inspection.as_ref(),
                action,
                file_id: Some(file_id),
                revision_id: request.revision_id,
                result: "failed",
            },
        )
        .await?;
        aster_forge_db::transaction::commit(txn).await?;
    }
    result
}

async fn prepare(
    state: &PrimaryAppState,
    claims: &Claims,
    ctx: &audit::AuditContext,
    scope: &AccessScope,
    inspection: Option<&WorkspaceAccess>,
    action: audit::AuditAction,
    target: (i64, Option<i64>),
) -> Result<AdminDownloadInfo> {
    let (file_id, revision_id) = target;
    let (file, blob, revision) = snapshot(state, file_id, revision_id).await?;
    ensure_file_resource_scope(&file, require_target(state, scope).await?)?;
    let download_payload = AccessPayload::Download {
        scope: *scope,
        file_id,
        revision_id: revision.id,
    };
    let grant_id = uuid::Uuid::new_v4().simple().to_string();
    let path = format!("/admin/content-access/{grant_id}/download");
    let mut resource = file::resolve_file_resource_handle_for_file(
        state,
        &file,
        &blob,
        file::FileResourcePathSet {
            download: path,
            image_preview: String::new(),
            thumbnail: String::new(),
        },
        &FileResourceHandleRequest {
            purpose: FileResourcePurpose::Download,
            delivery_mode: FileResourceDeliveryMode::DirectUrl,
            representation: FileResourceRepresentation::Original,
        },
        Some(match scope.scope_kind {
            AdminScopeKind::Personal => "personal",
            AdminScopeKind::Team => "team",
        }),
        Some(&revision.etag),
    )
    .await?;
    // URL resolution can contact a provider; keep it outside the database transaction.
    // No URL or durable grant is released until authority and mandatory audit both succeed.
    authorize_admin_actor(state, claims, AdminContentOperation::Download).await?;
    require_target(state, scope).await?;
    let txn = aster_forge_db::transaction::begin(state.writer_db()).await?;
    let grant = persist(
        &txn,
        claims,
        &download_payload,
        &grant_id,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "an admin content access transaction",
            ))?,
    )
    .await?;
    record(
        &state.forge_stores.audit_logs,
        &txn,
        ctx,
        AccessEvidence {
            scope,
            inspection,
            action,
            file_id: Some(file_id),
            revision_id: Some(revision.id),
            result: "initialized",
        },
    )
    .await?;
    aster_forge_db::transaction::commit(txn).await?;
    if resource.lifecycle.is_none() {
        resource.lifecycle = Some(crate::api::dto::files::FileResourceLifecycleInfo {
            expires_at: grant.expires_at,
        });
    }
    if resource.request.redirect_policy
        == crate::api::dto::files::FileResourceRedirectPolicy::MayCrossOrigin
    {
        file::record_download_metric(
            state,
            "admin",
            &file::DownloadOutcome::DirectRedirect {
                url: resource.request.url.clone(),
            },
        );
    }
    Ok(AdminDownloadInfo {
        resource,
        file_id,
        revision_id: revision.id,
        name: file.name,
        size: file.size,
    })
}

/// Streams the content authorized by an initialized administrator download grant.
///
/// The grant payload must be a download grant; range and conditional requests
/// are treated as transport-only retries of the already-audited initialization.
pub async fn download(
    state: &PrimaryAppState,
    claims: &Claims,
    id: &str,
    if_none_match: Option<&str>,
    range: Option<&HeaderValue>,
) -> Result<file::DownloadOutcome> {
    let grant =
        authorize_admin_content_access(state, claims, id, AdminContentOperation::Download).await?;
    let payload = grant.payload().clone();
    let AccessPayload::Download {
        scope: _,
        file_id,
        revision_id,
    } = payload
    else {
        return Err(denied(ApiErrorCode::AdminContentContextInvalid));
    };
    let result = async {
        let (file, blob, revision) = snapshot(state, file_id, Some(revision_id)).await?;
        grant
            .read
            .file_on(state.writer_db(), &file, &state.forge_stores.clock)
            .await?;
        let range = file::resolve_range_for_download_snapshot(&file, range)?;
        // The browser has already initialized access. A same-origin fallback stays streamed.
        file::build_stream_outcome_with_disposition_and_range(
            state,
            &file,
            &blob,
            file::DownloadDisposition::Attachment,
            if_none_match,
            range,
            &revision.etag,
        )
        .await
    }
    .await;
    // Initialization already committed the required audit. Range retries are transport only.
    file::record_download_result(state, "admin", range.is_some(), async { result }).await
}
