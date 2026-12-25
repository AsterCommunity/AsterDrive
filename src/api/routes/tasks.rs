//! API 路由：`tasks`。

use crate::api::middleware::auth::JwtAuth;
use crate::api::middleware::rate_limit;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::routes::team_scope;
use crate::config::{NetworkTrustConfig, RateLimitConfig};
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{
    auth::local::Claims,
    ops::audit::{self, AuditContext},
    task,
    workspace::storage::WorkspaceStorageScope,
};
use actix_web::middleware::Condition;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::{CreatedAtCursorQuery, LimitQuery, parse_datetime_id_cursor};
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, DateTimeIdCursor};
use aster_forge_middleware::actix::rate_limit::RateLimit;

/// Builds the personal `/api/v1/tasks` route scope behind JWT auth and the API rate
/// limiter (background task list, retry, cancel, offline download).
pub fn routes(
    rl: &RateLimitConfig,
    network_trust: &NetworkTrustConfig,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    let limiter = rate_limit::build_rate_limit(&rl.api, &network_trust.trusted_proxies);

    web::scope("/tasks")
        .wrap(JwtAuth)
        .wrap(Condition::new(rl.enabled, RateLimit::new(&limiter)))
        .route("", web::get().to(list_tasks))
        .route("/offline-download", web::post().to(create_offline_download))
        .route("/{id}", web::get().to(get_task))
        .route("/{id}/retry", web::post().to(retry_task))
        .route("/{id}/cancel", web::post().to(cancel_task))
}

/// Builds the team task route scope mounted under `/api/v1/teams/{team_id}/tasks`,
/// mirroring the personal task routes.
pub fn team_routes() -> actix_web::Scope {
    web::scope("/{team_id}/tasks")
        .route("", web::get().to(team_list_tasks))
        .route(
            "/offline-download",
            web::post().to(team_create_offline_download),
        )
        .route("/{id}", web::get().to(team_get_task))
        .route("/{id}/retry", web::post().to(team_retry_task))
        .route("/{id}/cancel", web::post().to(team_cancel_task))
}

/// Lists the current user's background tasks with pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/tasks",
    tag = "tasks",
    operation_id = "list_tasks",
    params(LimitQuery, CreatedAtCursorQuery),
    responses(
        (status = 200, description = "Background tasks", body = inline(ApiResponse<CursorPage<task::types::TaskInfo, DateTimeIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn list_tasks(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    query: web::Query<LimitQuery>,
    cursor: web::Query<CreatedAtCursorQuery>,
) -> Result<HttpResponse> {
    list_tasks_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        &query,
        &cursor,
    )
    .await
}

/// Returns one of the current user's background tasks by ID.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/tasks/{id}",
    tag = "tasks",
    operation_id = "get_task",
    params(("id" = i64, Path, description = "Task ID")),
    responses(
        (status = 200, description = "Task details", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    get_task_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
    )
    .await
}

/// Resets a failed personal task to its last checkpoint for retry, and records the
/// action in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/tasks/{id}/retry",
    tag = "tasks",
    operation_id = "retry_task",
    params(("id" = i64, Path, description = "Task ID")),
    responses(
        (status = 200, description = "Task reset for retry", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 400, description = "Task is not retryable"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn retry_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(&req, &claims);
    retry_task_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
        &ctx,
    )
    .await
}

/// Creates a personal offline download task that fetches an external URL into a
/// target folder, and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/tasks/offline-download",
    tag = "tasks",
    operation_id = "create_offline_download_task",
    request_body = task::types::CreateOfflineDownloadTaskParams,
    responses(
        (status = 200, description = "Offline download task created", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 400, description = "Invalid offline download request"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn create_offline_download(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<task::types::CreateOfflineDownloadTaskParams>,
) -> Result<HttpResponse> {
    create_offline_download_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        body.into_inner(),
    )
    .await
}

/// Lists the current user's background tasks in a team workspace with pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/tasks",
    tag = "teams",
    operation_id = "list_team_tasks",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        LimitQuery,
        CreatedAtCursorQuery
    ),
    responses(
        (status = 200, description = "Team tasks", body = inline(ApiResponse<CursorPage<task::types::TaskInfo, DateTimeIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_list_tasks(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    query: web::Query<LimitQuery>,
    cursor: web::Query<CreatedAtCursorQuery>,
) -> Result<HttpResponse> {
    list_tasks_response(
        state.get_ref(),
        team_scope(*path, claims.user_id),
        &query,
        &cursor,
    )
    .await
}

/// Returns one background task in a team workspace by ID.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/tasks/{id}",
    tag = "teams",
    operation_id = "get_team_task",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Task ID")
    ),
    responses(
        (status = 200, description = "Team task details", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_get_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, task_id) = path.into_inner();
    get_task_response(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        task_id,
    )
    .await
}

/// Resets a failed team task to its last checkpoint for retry, and records the
/// action in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/tasks/{id}/retry",
    tag = "teams",
    operation_id = "retry_team_task",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Task ID")
    ),
    responses(
        (status = 200, description = "Team task reset for retry", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 400, description = "Task is not retryable"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Task not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_retry_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, task_id) = path.into_inner();
    let ctx = AuditContext::from_request(&req, &claims);
    retry_task_response(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        task_id,
        &ctx,
    )
    .await
}

/// Creates a team offline download task that fetches an external URL into a target
/// folder, and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/tasks/offline-download",
    tag = "teams",
    operation_id = "create_team_offline_download_task",
    params(("team_id" = i64, Path, description = "Team ID")),
    request_body = task::types::CreateOfflineDownloadTaskParams,
    responses(
        (status = 200, description = "Team offline download task created", body = inline(ApiResponse<task::types::TaskInfo>)),
        (status = 400, description = "Invalid offline download request"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_create_offline_download(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<task::types::CreateOfflineDownloadTaskParams>,
) -> Result<HttpResponse> {
    create_offline_download_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(*path, claims.user_id),
        body.into_inner(),
    )
    .await
}

pub(crate) async fn list_tasks_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    query: &LimitQuery,
    cursor: &CreatedAtCursorQuery,
) -> Result<HttpResponse> {
    let after = parse_datetime_id_cursor(cursor.after_created_at, cursor.after_id, "task")?;
    let page =
        task::list_tasks_paginated_in_scope(state, scope, query.limit_or(20, 100), after).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(page)))
}

pub(crate) async fn get_task_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    task_id: i64,
) -> Result<HttpResponse> {
    let task = task::get_task_in_scope(state, scope, task_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}

pub(crate) async fn retry_task_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    task_id: i64,
    audit_ctx: &AuditContext,
) -> Result<HttpResponse> {
    let task = task::retry_task_in_scope_with_audit(state, scope, task_id, audit_ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}

pub(crate) async fn create_offline_download_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    body: task::types::CreateOfflineDownloadTaskParams,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(req, claims);
    let task =
        task::offline_download::create_offline_download_task_in_scope(state, scope, body).await?;
    audit::log_with_details(
        state,
        &ctx,
        audit::AuditAction::OfflineDownload,
        crate::services::ops::audit::AuditEntityType::Task,
        Some(task.id),
        Some(&task.display_name),
        || {
            audit::details(serde_json::json!({
                "task_id": task.id,
                "target_folder_id": match &task.payload {
                    task::types::TaskPayload::OfflineDownload(payload) => payload.target_folder_id,
                    _ => None,
                },
                "source": match &task.payload {
                    task::types::TaskPayload::OfflineDownload(payload) => payload.source_display_url.clone(),
                    _ => "external link".to_string(),
                },
            }))
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}

/// Requests cancellation of a personal task; committed changes are retained.
#[aster_forge_api_docs_macros::path(
    post,path="/api/v1/tasks/{id}/cancel",tag="tasks",operation_id="cancel_task",
    params(("id"=i64,Path,description="Task ID")),
    responses((status=200,description="Task canceled or cancellation requested; committed changes are retained",body=inline(ApiResponse<task::types::TaskInfo>)),(status=401,description="Unauthorized"),(status=404,description="Task not found"),(status=409,description="Task already finished")),security(("bearer"=[]))
)]
pub async fn cancel_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    id: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(&req, &claims);
    let task = task::cancel::request(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *id,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}

/// Requests cancellation of a team task; committed changes are retained.
#[aster_forge_api_docs_macros::path(
    post,path="/api/v1/teams/{team_id}/tasks/{id}/cancel",tag="teams",operation_id="cancel_team_task",
    params(("team_id"=i64,Path,description="Team ID"),("id"=i64,Path,description="Task ID")),
    responses((status=200,description="Task canceled or cancellation requested; committed changes are retained",body=inline(ApiResponse<task::types::TaskInfo>)),(status=401,description="Unauthorized"),(status=403,description="Forbidden"),(status=404,description="Task not found"),(status=409,description="Task already finished")),security(("bearer"=[]))
)]
pub(crate) async fn team_cancel_task(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    ids: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(&req, &claims);
    let (team_id, task_id) = ids.into_inner();
    let task = task::cancel::request(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        task_id,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(task)))
}
