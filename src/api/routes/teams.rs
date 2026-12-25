//! API 路由：`teams`。

pub use crate::api::dto::teams::*;
use crate::api::dto::validate_request;
use crate::api::middleware::auth::JwtAuth;
use crate::api::middleware::rate_limit;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::routes::{batch, folders, search, shares, tags, tasks, trash, webdav_accounts};
use crate::config::{NetworkTrustConfig, RateLimitConfig};
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{auth::local::Claims, ops::audit, workspace::team};
use actix_web::middleware::Condition;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_drive_model::types::TeamMemberRole;
use crate::api::pagination::StringIdCursorQuery;
use aster_forge_api::LimitQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};
use aster_forge_middleware::actix::rate_limit::RateLimit;

/// Builds the `/api/v1/teams` route scope behind JWT auth and the API rate limiter,
/// aggregating the team-scoped subroutes (batch, search, shares, tags, trash,
/// tasks, folders).
pub fn routes(
    rl: &RateLimitConfig,
    network_trust: &NetworkTrustConfig,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    let limiter = rate_limit::build_rate_limit(&rl.api, &network_trust.trusted_proxies);

    web::scope("/teams")
        .wrap(JwtAuth)
        .wrap(Condition::new(rl.enabled, RateLimit::new(&limiter)))
        .route("", web::get().to(list_teams))
        .route("", web::post().to(create_team))
        .route("/{id}", web::get().to(get_team))
        .route("/{id}", web::patch().to(patch_team))
        .route("/{id}", web::delete().to(delete_team))
        .route("/{id}/restore", web::post().to(restore_team))
        .route(
            "/{id}/activities/export",
            web::get().to(super::workspace_activities::export_team),
        )
        .route(
            "/{id}/activities",
            web::get().to(super::workspace_activities::team),
        )
        .route("/{id}/audit-logs", web::get().to(list_audit_logs))
        .route("/{id}/audit-logs/export", web::get().to(export_audit_logs))
        .route(
            "/{team_id}/webdav-accounts",
            web::get().to(webdav_accounts::list_team_accounts),
        )
        .route(
            "/{team_id}/webdav-accounts",
            web::post().to(webdav_accounts::create_team_account),
        )
        .route(
            "/{team_id}/webdav-accounts/{account_id}",
            web::patch().to(webdav_accounts::update_team_account),
        )
        .route(
            "/{team_id}/webdav-accounts/{account_id}",
            web::delete().to(webdav_accounts::delete_team_account),
        )
        .route("/{id}/members", web::get().to(list_members))
        .route("/{id}/members", web::post().to(add_member))
        .route(
            "/{id}/members/{member_user_id}",
            web::patch().to(patch_member),
        )
        .route(
            "/{id}/members/{member_user_id}",
            web::delete().to(delete_member),
        )
        .service(batch::team_routes())
        .service(search::team_routes())
        .service(shares::team_routes())
        .service(tags::team_routes())
        .service(trash::team_routes())
        .service(tasks::team_routes())
        .service(folders::team_routes())
}

/// Lists the teams visible to the signed-in user, with keyword filter, archived
/// toggle, and pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams",
    tag = "teams",
    operation_id = "list_teams",
    params(LimitQuery, StringIdCursorQuery, ListTeamsQuery),
    responses(
        (status = 200, description = "Teams visible to the signed-in user", body = inline(ApiResponse<CursorPage<team::TeamInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn list_teams(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<StringIdCursorQuery>,
    query: web::Query<ListTeamsQuery>,
) -> Result<HttpResponse> {
    let teams = team::list_teams_filtered(
        state.get_ref(),
        claims.user_id,
        query.archived.unwrap_or(false),
        query.keyword.as_deref(),
        page.limit_or(
            crate::api::dto::teams::DEFAULT_TEAM_LIST_LIMIT,
            crate::api::dto::teams::MAX_TEAM_LIST_LIMIT,
        ),
        cursor.cursor("team")?,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(teams)))
}

/// Creates a team owned by the current user (system admin required) and records the
/// change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams",
    tag = "teams",
    operation_id = "create_team",
    request_body = CreateTeamReq,
    responses(
        (status = 201, description = "Team created", body = inline(ApiResponse<team::TeamInfo>)),
        (status = 400, description = "Validation error"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "System admin required"),
    ),
    security(("bearer" = [])),
)]
pub async fn create_team(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateTeamReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let team = team::create_team_with_audit(
        state.get_ref(),
        claims.user_id,
        team::CreateTeamInput {
            name: body.name.clone(),
            description: body.description.clone(),
        },
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Created().json(crate::api::response::success(team)))
}

/// Returns a team's details if the caller is a member.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{id}",
    tag = "teams",
    operation_id = "get_team",
    params(("id" = i64, Path, description = "Team ID")),
    responses(
        (status = 200, description = "Team details", body = inline(ApiResponse<team::TeamInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn get_team(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let team = team::get_team(state.get_ref(), *path, claims.user_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(team)))
}

/// Updates a team's profile (name, description) as a team admin and records the
/// change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/teams/{id}",
    tag = "teams",
    operation_id = "patch_team",
    params(("id" = i64, Path, description = "Team ID")),
    request_body = PatchTeamReq,
    responses(
        (status = 200, description = "Team updated", body = inline(ApiResponse<team::TeamInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn patch_team(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<PatchTeamReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let team = team::update_team_with_audit(
        state.get_ref(),
        *path,
        claims.user_id,
        team::UpdateTeamInput {
            name: body.name.clone(),
            description: body.description.clone(),
        },
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(team)))
}

/// Archives a team (soft delete) as a team owner and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/teams/{id}",
    tag = "teams",
    operation_id = "delete_team",
    params(("id" = i64, Path, description = "Team ID")),
    responses(
        (status = 200, description = "Team archived"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_team(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    team::archive_team_with_audit(state.get_ref(), *path, claims.user_id, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Restores an archived team as a team owner and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{id}/restore",
    tag = "teams",
    operation_id = "restore_team",
    params(("id" = i64, Path, description = "Team ID")),
    responses(
        (status = 200, description = "Team restored", body = inline(ApiResponse<team::TeamInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn restore_team(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let team = team::restore_team_with_audit(state.get_ref(), *path, claims.user_id, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(team)))
}

/// Lists a team's audit log entries for members, with pagination and filtering.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{id}/audit-logs",
    tag = "teams",
    operation_id = "list_team_audit_logs",
    params(
        ("id" = i64, Path, description = "Team ID"),
        LimitQuery,
        StringIdCursorQuery,
        audit::AuditLogFilterQuery
    ),
    responses(
        (status = 200, description = "Team audit log entries", body = inline(ApiResponse<CursorPage<audit::TeamAuditEntryInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn list_audit_logs(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<StringIdCursorQuery>,
    query: web::Query<audit::AuditLogFilterQuery>,
) -> Result<HttpResponse> {
    let page = team::list_team_audit_entries(
        state.get_ref(),
        *path,
        claims.user_id,
        audit::AuditLogFilters::from_query(&query),
        page.limit_or(20, 200),
        cursor.cursor("team audit log")?,
    )
    .await?;

    Ok(HttpResponse::Ok().json(crate::api::response::success(page)))
}

/// Streams a team's audit log entries as a UTF-8 CSV export (owner or admin role
/// required), capped at 100000 rows.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{id}/audit-logs/export",
    tag = "teams",
    operation_id = "export_team_audit_logs",
    params(
        ("id" = i64, Path, description = "Team ID"),
        audit::AuditLogFilterQuery
    ),
    responses(
        (status = 200, description = "UTF-8 CSV stream with at most 100000 audit rows", content_type = "text/csv"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Team owner or admin role is required"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
        (status = 507, description = "The 100000-row export limit was exceeded"),
    ),
    security(("bearer" = [])),
)]
pub async fn export_audit_logs(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    query: web::Query<audit::AuditLogFilterQuery>,
) -> Result<HttpResponse> {
    let export = team::export_team_audit_entries(
        state.get_ref(),
        *path,
        claims.user_id,
        audit::AuditLogFilters::from_query(&query),
    )
    .await?;
    Ok(crate::api::routes::audit_csv::response(export))
}

/// Lists a team's members with pagination, filtering, and sorting.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{id}/members",
    tag = "teams",
    operation_id = "list_team_members",
    params(
        ("id" = i64, Path, description = "Team ID"),
        LimitQuery,
        StringIdCursorQuery,
        ListTeamMembersQuery
    ),
    responses(
        (status = 200, description = "Team members", body = inline(ApiResponse<team::TeamMemberPage>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn list_members(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<StringIdCursorQuery>,
    query: web::Query<ListTeamMembersQuery>,
) -> Result<HttpResponse> {
    let members = team::list_members(
        state.get_ref(),
        *path,
        claims.user_id,
        {
            let mut filters = team::TeamMemberListFilters::from_inputs(
                query.keyword.as_deref(),
                query.role,
                query.status,
            );
            filters.sort_by = query.sort_by();
            filters.sort_order = query.sort_order();
            filters
        },
        page.limit_or(20, 100),
        cursor.cursor("team member")?,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(members)))
}

/// Adds a member to a team (role defaults to member) as a team admin and records
/// the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{id}/members",
    tag = "teams",
    operation_id = "add_team_member",
    params(("id" = i64, Path, description = "Team ID")),
    request_body = AddTeamMemberReq,
    responses(
        (status = 201, description = "Member added", body = inline(ApiResponse<team::TeamMemberInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn add_member(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<AddTeamMemberReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let member = team::add_member_with_audit(
        state.get_ref(),
        *path,
        claims.user_id,
        team::AddTeamMemberInput {
            user_id: body.user_id,
            identifier: body.identifier.clone(),
            role: body.role.unwrap_or(TeamMemberRole::Member),
        },
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Created().json(crate::api::response::success(member)))
}

/// Changes a team member's role as a team admin and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/teams/{id}/members/{member_user_id}",
    tag = "teams",
    operation_id = "patch_team_member",
    params(
        ("id" = i64, Path, description = "Team ID"),
        ("member_user_id" = i64, Path, description = "Member user ID")
    ),
    request_body = PatchTeamMemberReq,
    responses(
        (status = 200, description = "Member updated", body = inline(ApiResponse<team::TeamMemberInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn patch_member(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
    body: web::Json<PatchTeamMemberReq>,
) -> Result<HttpResponse> {
    let (team_id, member_user_id) = path.into_inner();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let member = team::update_member_role_with_audit(
        state.get_ref(),
        team_id,
        claims.user_id,
        member_user_id,
        body.role,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(member)))
}

/// Removes a member from a team as a team admin and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/teams/{id}/members/{member_user_id}",
    tag = "teams",
    operation_id = "delete_team_member",
    params(
        ("id" = i64, Path, description = "Team ID"),
        ("member_user_id" = i64, Path, description = "Member user ID")
    ),
    responses(
        (status = 200, description = "Member removed"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_member(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse> {
    let (team_id, member_user_id) = path.into_inner();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    team::remove_member_with_audit(
        state.get_ref(),
        team_id,
        claims.user_id,
        member_user_id,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}
