//! 管理员 API 路由：`shares`。

use crate::api::dto::admin::AdminShareListQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{auth::local::Claims, ops::audit, share};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::LimitQuery;
use aster_forge_api::SortValueIdCursorQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};

/// Lists all shares across users with pagination, filtering, and sorting.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/shares",
    tag = "admin",
    operation_id = "list_all_shares",
    params(LimitQuery, SortValueIdCursorQuery, AdminShareListQuery),
    responses(
        (status = 200, description = "All shares", body = inline(ApiResponse<CursorPage<share::ShareInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_all_shares(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    cursor: web::Query<SortValueIdCursorQuery>,
    query: web::Query<AdminShareListQuery>,
) -> Result<HttpResponse> {
    let shares = share::list_paginated(
        state.get_ref(),
        page.limit_or(50, 100),
        cursor.cursor("share")?,
        query.sort_by(),
        query.sort_order(),
        query.target_type,
        query.user_id,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(shares)))
}

/// Deletes any share by ID regardless of owner, and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/admin/shares/{id}",
    tag = "admin",
    operation_id = "admin_delete_share",
    params(("id" = i64, Path, description = "Share ID")),
    responses(
        (status = 200, description = "Share deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Share not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn admin_delete_share(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let share = share::admin_delete_share(state.get_ref(), *path).await?;
    let target = match share::share_target_for_share(&share) {
        Ok(target) => Some(target),
        Err(error) => {
            tracing::warn!(
                share_id = share.id,
                "failed to resolve share delete audit target after admin delete: {error}"
            );
            None
        }
    };
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminDeleteShare,
        crate::services::ops::audit::AuditEntityType::Share,
        Some(*path),
        Some(&share.token),
        || {
            audit::details(audit::ShareDeleteAuditDetails {
                token: &share.token,
                target_type: target.as_ref().map(|target| target.r#type),
                target_id: target.as_ref().map(|target| target.id),
                team_id: share.team_id,
                has_password: share.password.is_some(),
                expires_at: share.expires_at,
                max_downloads: share.max_downloads,
            })
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}
