//! API 路由：`folders`。

use crate::api::api_error_code::ApiErrorCode;
pub use crate::api::dto::folders::*;
use crate::api::dto::validate_request;
use crate::api::middleware::auth::JwtAuth;
use crate::api::middleware::rate_limit;
use crate::api::pagination::FolderListQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::routes::{files, team_scope};
use crate::config::{NetworkTrustConfig, RateLimitConfig};
use crate::errors::{Result, auth_forbidden_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::{
    auth::local::Claims, files::folder, ops::audit::AuditContext,
    workspace::storage::WorkspaceStorageScope,
};
use actix_web::middleware::Condition;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::NullablePatch;
use aster_forge_middleware::actix::rate_limit::RateLimit;

/// Builds the personal `/api/v1/folders` route scope behind JWT auth and the API
/// rate limiter.
pub fn routes(
    rl: &RateLimitConfig,
    network_trust: &NetworkTrustConfig,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    let limiter = rate_limit::build_rate_limit(&rl.api, &network_trust.trusted_proxies);

    web::scope("/folders")
        .wrap(JwtAuth)
        .wrap(Condition::new(rl.enabled, RateLimit::new(&limiter)))
        .route("", web::get().to(list_root))
        .route("", web::post().to(create_folder))
        .route("/{id}", web::get().to(list_folder))
        .route(
            "/{id}/activities",
            web::get().to(super::workspace_activities::folder),
        )
        .route("/{id}/info", web::get().to(get_folder_info))
        .route("/{id}/ancestors", web::get().to(get_ancestors))
        .route("/{id}/lock", web::post().to(set_lock))
        .route("/{id}/icon", web::put().to(set_icon))
        .route("/{id}/copy", web::post().to(copy_folder))
        .route("/{id}", web::delete().to(delete_folder))
        .route("/{id}", web::patch().to(patch_folder))
}

/// Builds the team folder route scope mounted under `/api/v1/teams/{team_id}`;
/// mirrors the personal folder routes and embeds the team file routes.
pub fn team_routes() -> actix_web::Scope {
    web::scope("/{team_id}")
        .route("/folders", web::get().to(team_list_root))
        .route("/folders", web::post().to(team_create_folder))
        .route("/folders/{id}", web::get().to(team_list_folder))
        .route(
            "/folders/{id}/activities",
            web::get().to(super::workspace_activities::team_folder),
        )
        .route("/folders/{id}/info", web::get().to(team_get_folder_info))
        .route("/folders/{id}", web::patch().to(team_patch_folder))
        .route("/folders/{id}", web::delete().to(team_delete_folder))
        .route("/folders/{id}/lock", web::post().to(team_set_lock))
        .route("/folders/{id}/icon", web::put().to(team_set_icon))
        .route("/folders/{id}/copy", web::post().to(team_copy_folder))
        .route("/folders/{id}/ancestors", web::get().to(team_get_ancestors))
        .service(files::team_routes())
}

/// Creates a folder in a personal workspace.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/folders",
    tag = "folders",
    operation_id = "create_folder",
    request_body = CreateFolderReq,
    responses(
        (status = 201, description = "Folder created", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn create_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateFolderReq>,
) -> Result<HttpResponse> {
    create_folder_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        &body,
    )
    .await
}

/// Lists the contents of the personal workspace root (files and folders).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/folders",
    tag = "folders",
    operation_id = "list_root",
    params(FolderListQuery),
    responses(
        (status = 200, description = "Root folder contents", body = inline(ApiResponse<folder::FolderContents>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn list_root(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    query: web::Query<FolderListQuery>,
) -> Result<HttpResponse> {
    list_folder_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        None,
        &query,
    )
    .await
}

/// Lists the contents of a personal folder (files and folders).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/folders/{id}",
    tag = "folders",
    operation_id = "list_folder",
    params(("id" = i64, Path, description = "Folder ID"), FolderListQuery),
    responses(
        (status = 200, description = "Folder contents", body = inline(ApiResponse<folder::FolderContents>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    query: web::Query<FolderListQuery>,
) -> Result<HttpResponse> {
    list_folder_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        Some(*path),
        &query,
    )
    .await
}

/// Returns a personal folder's info, including its storage usage.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/folders/{id}/info",
    tag = "folders",
    operation_id = "get_folder_info",
    params(("id" = i64, Path, description = "Folder ID")),
    responses(
        (status = 200, description = "Folder info", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_folder_info(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    get_folder_info_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
    )
    .await
}

/// Returns the ancestor chain of a personal folder from the root down to it.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/folders/{id}/ancestors",
    tag = "folders",
    operation_id = "get_folder_ancestors",
    params(("id" = i64, Path, description = "Folder ID")),
    responses(
        (status = 200, description = "Folder ancestors", body = inline(ApiResponse<Vec<folder::FolderAncestorItem>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_ancestors(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    get_ancestors_response(
        state.get_ref(),
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
    )
    .await
}

/// Moves a personal folder tree to trash; returns 202 with a task when the deletion
/// is queued for large trees, and 409 while a trash purge is pending or active.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/folders/{id}",
    tag = "folders",
    operation_id = "delete_folder",
    params(("id" = i64, Path, description = "Folder ID")),
    responses(
        (status = 409, description = "Trash purge is pending or active (trash.purge_in_progress)"),
        (status = 200, description = "Folder deleted"),
        (status = 202, description = "Folder deletion queued", body = inline(ApiResponse<crate::services::task::types::TaskInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    delete_folder_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
    )
    .await
}

/// Renames or moves a personal folder; storage policy changes are rejected here and
/// must go through the admin-only folder policy API.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/folders/{id}",
    tag = "folders",
    operation_id = "patch_folder",
    params(("id" = i64, Path, description = "Folder ID")),
    request_body = PatchFolderReq,
    responses(
        (status = 200, description = "Folder updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn patch_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<PatchFolderReq>,
) -> Result<HttpResponse> {
    patch_folder_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
        &body,
    )
    .await
}

// ── Lock ────────────────────────────────────────────────────────────

/// Toggles a personal folder's manual lock state.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/folders/{id}/lock",
    tag = "folders",
    operation_id = "set_folder_lock",
    params(("id" = i64, Path, description = "Folder ID")),
    request_body = SetLockReq,
    responses(
        (status = 200, description = "Lock state updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn set_lock(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<SetLockReq>,
) -> Result<HttpResponse> {
    set_lock_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
        body.locked,
    )
    .await
}

/// Sets a personal folder's custom icon.
#[aster_forge_api_docs_macros::path(
    put,
    path = "/api/v1/folders/{id}/icon",
    tag = "folders",
    operation_id = "set_folder_icon",
    params(("id" = i64, Path, description = "Folder ID")),
    request_body = folder::FolderIcon,
    responses(
        (status = 200, description = "Folder icon updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 400, description = "Invalid folder icon"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn set_icon(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<folder::FolderIcon>,
) -> Result<HttpResponse> {
    set_icon_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
        body.into_inner(),
    )
    .await
}

// ── Copy ───────────────────────────────────────────────────────────

/// Recursively copies a personal folder tree into a target parent folder.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/folders/{id}/copy",
    tag = "folders",
    operation_id = "copy_folder",
    params(("id" = i64, Path, description = "Source folder ID")),
    request_body = CopyFolderReq,
    responses(
        (status = 201, description = "Folder copied", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn copy_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<CopyFolderReq>,
) -> Result<HttpResponse> {
    copy_folder_response(
        state.get_ref(),
        &claims,
        &req,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        *path,
        &body,
    )
    .await
}

/// Lists the contents of a team workspace's root (files and folders).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/folders",
    tag = "teams",
    operation_id = "list_team_root",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        FolderListQuery
    ),
    responses(
        (status = 200, description = "Team root folder contents", body = inline(ApiResponse<folder::FolderContents>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_list_root(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    query: web::Query<FolderListQuery>,
) -> Result<HttpResponse> {
    list_folder_response(
        state.get_ref(),
        team_scope(*path, claims.user_id),
        None,
        &query,
    )
    .await
}

/// Creates a folder in a team workspace.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/folders",
    tag = "teams",
    operation_id = "create_team_folder",
    params(("team_id" = i64, Path, description = "Team ID")),
    request_body = CreateFolderReq,
    responses(
        (status = 201, description = "Team folder created", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_create_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    req: HttpRequest,
    body: web::Json<CreateFolderReq>,
) -> Result<HttpResponse> {
    create_folder_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(*path, claims.user_id),
        &body,
    )
    .await
}

/// Lists the contents of a team folder (files and folders).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/folders/{id}",
    tag = "teams",
    operation_id = "list_team_folder",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID"),
        FolderListQuery
    ),
    responses(
        (status = 200, description = "Team folder contents", body = inline(ApiResponse<folder::FolderContents>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_list_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<(i64, i64)>,
    query: web::Query<FolderListQuery>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    list_folder_response(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        Some(folder_id),
        &query,
    )
    .await
}

/// Returns a team folder's info, including its storage usage.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/folders/{id}/info",
    tag = "teams",
    operation_id = "get_team_folder_info",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    responses(
        (status = 200, description = "Team folder info", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_get_folder_info(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    get_folder_info_response(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        folder_id,
    )
    .await
}

/// Returns the ancestor chain of a team folder from the team root down to it.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/folders/{id}/ancestors",
    tag = "teams",
    operation_id = "get_team_folder_ancestors",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    responses(
        (status = 200, description = "Team folder ancestors", body = inline(ApiResponse<Vec<folder::FolderAncestorItem>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_get_ancestors(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    get_ancestors_response(
        state.get_ref(),
        team_scope(team_id, claims.user_id),
        folder_id,
    )
    .await
}

/// Moves a team folder tree to trash; returns 202 with a task when the deletion is
/// queued for large trees, and 409 while a trash purge is pending or active.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/teams/{team_id}/folders/{id}",
    tag = "teams",
    operation_id = "delete_team_folder",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    responses(
        (status = 409, description = "Trash purge is pending or active (trash.purge_in_progress)"),
        (status = 200, description = "Team folder deleted"),
        (status = 202, description = "Team folder deletion queued", body = inline(ApiResponse<crate::services::task::types::TaskInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_delete_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    delete_folder_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(team_id, claims.user_id),
        folder_id,
    )
    .await
}

/// Renames or moves a team folder; storage policy changes are rejected here and
/// must go through the admin-only folder policy API.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/teams/{team_id}/folders/{id}",
    tag = "teams",
    operation_id = "patch_team_folder",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    request_body = PatchFolderReq,
    responses(
        (status = 200, description = "Team folder updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_patch_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
    body: web::Json<PatchFolderReq>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    patch_folder_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(team_id, claims.user_id),
        folder_id,
        &body,
    )
    .await
}

/// Recursively copies a team folder tree into a target parent folder.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/folders/{id}/copy",
    tag = "teams",
    operation_id = "copy_team_folder",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Source folder ID")
    ),
    request_body = CopyFolderReq,
    responses(
        (status = 201, description = "Team folder copied", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_copy_folder(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
    body: web::Json<CopyFolderReq>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    copy_folder_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(team_id, claims.user_id),
        folder_id,
        &body,
    )
    .await
}

/// Toggles a team folder's manual lock state.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/folders/{id}/lock",
    tag = "teams",
    operation_id = "set_team_folder_lock",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    request_body = SetLockReq,
    responses(
        (status = 200, description = "Lock state updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_set_lock(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
    body: web::Json<SetLockReq>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    set_lock_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(team_id, claims.user_id),
        folder_id,
        body.locked,
    )
    .await
}

/// Sets a team folder's custom icon.
#[aster_forge_api_docs_macros::path(
    put,
    path = "/api/v1/teams/{team_id}/folders/{id}/icon",
    tag = "teams",
    operation_id = "set_team_folder_icon",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("id" = i64, Path, description = "Folder ID")
    ),
    request_body = folder::FolderIcon,
    responses(
        (status = 200, description = "Folder icon updated", body = inline(ApiResponse<crate::services::workspace::models::FolderInfo>)),
        (status = 400, description = "Invalid folder icon"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Folder not found"),
    ),
    security(("bearer" = [])),
)]
pub(crate) async fn team_set_icon(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
    body: web::Json<folder::FolderIcon>,
) -> Result<HttpResponse> {
    let (team_id, folder_id) = path.into_inner();
    set_icon_response(
        state.get_ref(),
        &claims,
        &req,
        team_scope(team_id, claims.user_id),
        folder_id,
        body.into_inner(),
    )
    .await
}

pub(crate) async fn create_folder_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    body: &CreateFolderReq,
) -> Result<HttpResponse> {
    validate_request(body)?;
    let ctx = AuditContext::from_request(req, claims);
    let folder = folder::create_in_scope_with_audit(
        state,
        scope,
        &body.name,
        body.parent_id,
        crate::services::files::lock::LockMutationCredentials::None,
        &ctx,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    Ok(HttpResponse::Created().json(crate::api::response::success(folder)))
}

pub(crate) async fn list_folder_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    query: &FolderListQuery,
) -> Result<HttpResponse> {
    let params = folder::FolderListParams::from_query(query)?;
    let contents = folder::list_in_scope(state, scope, parent_id, &params).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(contents)))
}

pub(crate) async fn get_ancestors_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<HttpResponse> {
    let ancestors = folder::get_ancestors_in_scope(state, scope, folder_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(ancestors)))
}

pub(crate) async fn get_folder_info_response(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<HttpResponse> {
    let folder = folder::get_info_with_storage_used_in_scope(state, scope, folder_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(folder)))
}

pub(crate) async fn delete_folder_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(req, claims);
    match folder::delete_in_scope_with_audit(
        state,
        scope,
        folder_id,
        &ctx,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?
    {
        folder::FolderTreeMutationDispatch::Completed => {
            Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
        }
        folder::FolderTreeMutationDispatch::Queued(task) => {
            Ok(HttpResponse::Accepted().json(crate::api::response::success(task)))
        }
    }
}

pub(crate) async fn patch_folder_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    body: &PatchFolderReq,
) -> Result<HttpResponse> {
    validate_request(body)?;
    if body.includes_policy_id() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthAdminRequired,
            "omit policy_id from regular folder PATCH requests unless changing storage policy; binding or clearing a folder storage policy requires the admin-only folder storage policy API with an admin token",
        ));
    }
    let ctx = AuditContext::from_request(req, claims);
    let folder = folder::update_in_scope_with_audit(
        state,
        scope,
        folder_id,
        body.name.clone(),
        body.parent_id,
        NullablePatch::Absent,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(folder)))
}

pub(crate) async fn set_lock_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    locked: bool,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(req, claims);
    let folder =
        folder::set_lock_in_scope_with_audit(state, scope, folder_id, locked, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(folder)))
}

pub(crate) async fn set_icon_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    icon: folder::FolderIcon,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(req, claims);
    let folder = folder::set_icon_in_scope_with_audit(state, scope, folder_id, icon, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(folder)))
}

pub(crate) async fn copy_folder_response(
    state: &PrimaryAppState,
    claims: &Claims,
    req: &HttpRequest,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    body: &CopyFolderReq,
) -> Result<HttpResponse> {
    let ctx = AuditContext::from_request(req, claims);
    let folder =
        folder::copy_folder_in_scope_with_audit(state, scope, folder_id, body.parent_id, &ctx)
            .await?;
    Ok(HttpResponse::Created().json(crate::api::response::success(folder)))
}
