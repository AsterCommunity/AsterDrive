//! 管理员 API 路由：`files` / `file-blobs` observability and maintenance.

use crate::api::dto::admin::CreateBlobMaintenanceTaskReq;
use crate::api::dto::validate_request;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::files::admin::models::{AdminFileBlobListQuery, AdminFileListQuery};
use crate::services::{auth::local::Claims, files::admin, ops::audit, task};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::LimitQuery;
use aster_forge_api::SortValueIdCursorQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};

/// Lists all files across workspaces with pagination, filtering, and a blob summary.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/files",
    tag = "admin",
    operation_id = "admin_list_files",
    params(LimitQuery, SortValueIdCursorQuery, AdminFileListQuery),
    responses(
        (status = 200, description = "List files with current blob summary", body = inline(ApiResponse<CursorPage<crate::services::files::admin::models::AdminFileInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_files(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<SortValueIdCursorQuery>,
    query: web::Query<AdminFileListQuery>,
) -> Result<HttpResponse> {
    let page = admin::list_files(
        state.get_ref(),
        page.limit_or(50, 100),
        cursor.cursor("file")?,
        &query,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(page)))
}

/// Returns admin file details including the current blob and version summaries.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/files/{id}",
    tag = "admin",
    operation_id = "admin_get_file",
    params(("id" = i64, Path, description = "File ID")),
    responses(
        (status = 200, description = "File details with current blob and version summaries", body = inline(ApiResponse<crate::services::files::admin::models::AdminFileDetail>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn get_file(
    state: web::Data<PrimaryAppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let file = admin::get_file(state.get_ref(), *path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(file)))
}

/// Lists file blobs with pagination and filtering.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/file-blobs",
    tag = "admin",
    operation_id = "admin_list_file_blobs",
    params(LimitQuery, SortValueIdCursorQuery, AdminFileBlobListQuery),
    responses(
        (status = 200, description = "List file blobs", body = inline(ApiResponse<CursorPage<crate::services::files::admin::models::AdminFileBlobInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_file_blobs(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<SortValueIdCursorQuery>,
    query: web::Query<AdminFileBlobListQuery>,
) -> Result<HttpResponse> {
    let page = admin::list_blobs(
        state.get_ref(),
        page.limit_or(50, 100),
        cursor.cursor("file blob")?,
        &query,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(page)))
}

/// Returns blob details including the files and versions referencing it.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/file-blobs/{id}",
    tag = "admin",
    operation_id = "admin_get_file_blob",
    params(("id" = i64, Path, description = "File blob ID")),
    responses(
        (status = 200, description = "File blob details with file and version references", body = inline(ApiResponse<crate::services::files::admin::models::AdminFileBlobDetail>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn get_file_blob(
    state: web::Data<PrimaryAppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let blob = admin::get_blob(state.get_ref(), *path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(blob)))
}

/// Creates a background blob maintenance task (e.g. re-upload or verification) for the
/// given blob IDs, and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/file-blobs/maintenance",
    tag = "admin",
    operation_id = "admin_create_blob_maintenance_task",
    request_body = CreateBlobMaintenanceTaskReq,
    responses(
        (status = 200, description = "Blob maintenance task created", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 400, description = "Validation error"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn create_blob_maintenance_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateBlobMaintenanceTaskReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let task = task::blob_maintenance::create_blob_maintenance_task_for_admin(
        state.get_ref(),
        claims.user_id,
        body.action,
        body.blob_ids.clone(),
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminCreateBlobMaintenanceTask,
        audit::AuditEntityType::Task,
        Some(task.id),
        Some(&task.display_name),
        || {
            audit::details(audit::AdminBlobMaintenanceAuditDetails {
                action: body.action,
                blob_ids: body.blob_ids.as_deref(),
            })
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}
