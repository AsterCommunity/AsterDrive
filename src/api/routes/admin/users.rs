//! 管理员 API 路由：`users`。

use crate::api::api_error_code::ApiErrorCode;
use crate::api::dto::admin::{
    AdminUserListQuery, CreateUserInvitationReq, CreateUserReq, PatchUserReq, ResetUserPasswordReq,
};
use crate::api::dto::validate_request;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{
    auth::local::{self, Claims},
    auth::mfa,
    ops::audit,
    user::account,
    user::invitation,
    user::profile,
};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::SortValueIdCursorQuery;
use aster_forge_api::{CreatedAtCursorQuery, LimitQuery, parse_datetime_id_cursor};
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, DateTimeIdCursor, StringIdCursor};
use aster_forge_auth::sessions::{Actor, SessionProof};

async fn invitation_actor_proof(
    state: &PrimaryAppState,
    req: &HttpRequest,
) -> Result<SessionProof> {
    let live = local::current_live(state, req).await?;
    SessionProof::new(&live).map_err(|_| {
        crate::errors::auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordChangeRequired,
            "a restricted session cannot manage invitations",
        )
    })
}

/// Creates a user account directly (no invitation) and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/users",
    tag = "admin",
    operation_id = "create_user",
    request_body = CreateUserReq,
    responses(
        (status = 201, description = "User created", body = inline(ApiResponse<crate::services::user::account::CreateUserOutput>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 400, description = "Validation error"),
    ),
    security(("bearer" = [])),
)]
pub async fn create_user(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateUserReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let body = body.into_inner();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let output = account::create_with_audit(
        state.get_ref(),
        account::CreateUserInput {
            username: &body.username,
            email: &body.email,
            password: body.password.as_deref(),
            must_change_password: body.must_change_password,
        },
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Created().json(crate::api::response::success(output)))
}

/// Lists users with cursor pagination, keyword filtering, and sorting.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/users",
    tag = "admin",
    operation_id = "list_users",
    params(LimitQuery, SortValueIdCursorQuery, AdminUserListQuery),
    responses(
        (status = 200, description = "List users", body = inline(ApiResponse<CursorPage<crate::services::user::account::UserInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_users(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    cursor_query: web::Query<SortValueIdCursorQuery>,
    query: web::Query<AdminUserListQuery>,
) -> Result<HttpResponse> {
    let cursor = cursor_query.cursor("admin user")?;
    let users = account::list_paginated(
        state.get_ref(),
        page.limit_or(50, 100),
        cursor,
        account::UserListFilters::from_inputs(
            query.keyword.as_deref(),
            query.role,
            query.status,
            query.sort_by(),
            query.sort_order(),
        ),
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(users)))
}

/// Creates an email invitation for a new user and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/users/invitations",
    tag = "admin",
    operation_id = "admin_create_user_invitation",
    request_body = CreateUserInvitationReq,
    responses(
        (status = 201, description = "User invitation created", body = inline(ApiResponse<crate::services::user::invitation::AdminUserInvitationInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 400, description = "Validation error"),
    ),
    security(("bearer" = [])),
)]
pub async fn create_user_invitation(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateUserInvitationReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let proof = invitation_actor_proof(state.get_ref(), &req).await?;
    let origin = local::request_origin(&req)?;
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    let invitation = invitation::issue_invitation(
        state.get_ref(),
        Actor::Session(&proof),
        &body.email,
        &origin,
        &audit_info,
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminCreateInvitation,
        audit::AuditEntityType::Invitation,
        Some(invitation.id),
        invitation.email.as_deref(),
        || invitation_audit_details(&invitation),
    )
    .await;
    Ok(HttpResponse::Created().json(crate::api::response::success(invitation)))
}

/// Lists user invitations with cursor pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/users/invitations",
    tag = "admin",
    operation_id = "admin_list_user_invitations",
    params(LimitQuery, CreatedAtCursorQuery),
    responses(
        (status = 200, description = "List user invitations", body = inline(ApiResponse<CursorPage<crate::services::user::invitation::AdminUserInvitationInfo, DateTimeIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_user_invitations(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    cursor_query: web::Query<CreatedAtCursorQuery>,
) -> Result<HttpResponse> {
    let cursor = parse_datetime_id_cursor(
        cursor_query.after_created_at,
        cursor_query.after_id,
        "user invitation",
    )?;
    let invitations =
        invitation::list_invitations(state.get_ref(), page.limit_or(20, 100), cursor).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(invitations)))
}

/// Revokes a pending user invitation and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/users/invitations/{id}/revoke",
    tag = "admin",
    operation_id = "admin_revoke_user_invitation",
    params(("id" = i64, Path, description = "Invitation ID")),
    responses(
        (status = 200, description = "User invitation revoked", body = inline(ApiResponse<crate::services::user::invitation::AdminUserInvitationInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 400, description = "Invitation cannot be revoked"),
        (status = 404, description = "Invitation not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn revoke_user_invitation(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let proof = invitation_actor_proof(state.get_ref(), &req).await?;
    let invitation =
        invitation::revoke_invitation(state.get_ref(), Actor::Session(&proof), *path).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminRevokeInvitation,
        audit::AuditEntityType::Invitation,
        Some(invitation.id),
        invitation.email.as_deref(),
        || invitation_audit_details(&invitation),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(invitation)))
}

fn invitation_audit_details(
    invitation: &invitation::AdminUserInvitationInfo,
) -> Option<serde_json::Value> {
    audit::details(audit::InvitationAuditDetails {
        email: invitation.email.as_deref(),
        status: invitation.status,
        invited_by: invitation.invited_by,
        accepted_user_id: invitation.accepted_user_id,
        expires_at: invitation.expires_at,
        mail_queued: invitation.mail_queued,
    })
}

/// Returns a single user by ID.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/users/{id}",
    tag = "admin",
    operation_id = "get_user",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User details", body = inline(ApiResponse<crate::services::user::account::UserInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_user(
    state: web::Data<PrimaryAppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let user = account::get(state.get_ref(), *path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(user)))
}

/// Revokes all active sessions of a user, forcing re-login, and records the action
/// in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/users/{id}/sessions/revoke",
    tag = "admin",
    operation_id = "revoke_user_sessions",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User sessions revoked"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn revoke_user_sessions(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    local::revoke_user_sessions_with_audit(state.get_ref(), *path, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Updates user role, status, quota, or policy group assignment and records the
/// change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/admin/users/{id}",
    tag = "admin",
    operation_id = "update_user",
    params(("id" = i64, Path, description = "User ID")),
    request_body = PatchUserReq,
    responses(
        (status = 200, description = "User updated", body = inline(ApiResponse<crate::services::user::account::UserInfo>)),
        (status = 400, description = "Bad request, for example when policy_group_id cannot be null"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn update_user(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<PatchUserReq>,
) -> Result<HttpResponse> {
    let target_id = *path;
    validate_request(&*body)?;
    let body = body.into_inner();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let user = account::update_with_audit(
        state.get_ref(),
        account::UpdateUserInput {
            id: target_id,
            email_verified: body.email_verified,
            role: body.role,
            status: body.status,
            must_change_password: body.must_change_password,
            storage_quota: body.storage_quota,
            policy_group_id: body.policy_group_id,
        },
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(user)))
}

/// Resets a user's password to an admin-provided value and records the change in the
/// audit log. The password never appears in audit or log output.
#[aster_forge_api_docs_macros::path(
    put,
    path = "/api/v1/admin/users/{id}/password",
    tag = "admin",
    operation_id = "reset_user_password",
    params(("id" = i64, Path, description = "User ID")),
    request_body = ResetUserPasswordReq,
    responses(
        (status = 200, description = "User password reset"),
        (status = 400, description = "Validation error"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn reset_user_password(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<ResetUserPasswordReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    local::set_password_with_audit(state.get_ref(), *path, &body.password, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Clears a user's MFA configuration (authenticators, recovery codes, and pending
/// login flows) and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/admin/users/{id}/mfa",
    tag = "admin",
    operation_id = "reset_user_mfa",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User MFA configuration cleared; this resets authenticators, recovery codes, and pending MFA login flows without deleting the user"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn reset_user_mfa(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    mfa::reset_user_mfa(state.get_ref(), *path, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Permanently deletes a user account, closes its access, and queues the purge of its
/// content; records the deletion in the audit log. Refuses removing the last active
/// administrator.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/admin/users/{id}",
    tag = "admin",
    operation_id = "force_delete_user",
    params(("id" = i64, Path, description = "User ID")),
    responses(
        (status = 200, description = "User deleted; content purge queued", body = inline(ApiResponse<crate::services::user::account::DeletedUserOutput>)),
        (status = 400, description = "Cannot delete the last active administrator"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Admin required"),
        (status = 404, description = "User not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn force_delete_user(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let deleted = account::force_delete_with_audit(state.get_ref(), *path, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(deleted)))
}

/// Returns a user's avatar image in WebP format at the requested size (512 or 1024).
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/users/{id}/avatar/{size}",
    tag = "admin",
    operation_id = "get_user_avatar",
    params(
        ("id" = i64, Path, description = "User ID"),
        ("size" = u32, Path, description = "Avatar size (512 or 1024)")
    ),
    responses(
        (status = 200, description = "Avatar image (WebP)"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Avatar not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_user_avatar(
    state: web::Data<PrimaryAppState>,
    path: web::Path<(i64, u32)>,
) -> Result<HttpResponse> {
    let (user_id, size) = path.into_inner();
    let bytes = profile::get_avatar_bytes(state.get_ref(), user_id, size).await?;
    Ok(profile::avatar_image_response(bytes))
}
