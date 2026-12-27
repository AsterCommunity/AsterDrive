//! 管理员 API 路由：`audit_logs`。

use crate::api::dto::admin::AdminAuditLogSortQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit;
use actix_web::{HttpResponse, web};
use aster_forge_api::LimitQuery;
use aster_forge_api::SortValueIdCursorQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};

/// Lists system audit log entries with pagination, filtering, and sorting.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/audit-logs",
    tag = "admin",
    operation_id = "list_audit_logs",
    params(
        LimitQuery,
        audit::AuditLogFilterQuery,
        AdminAuditLogSortQuery,
        SortValueIdCursorQuery
    ),
    responses(
        (status = 200, description = "Audit log entries", body = inline(ApiResponse<CursorPage<audit::AuditLogEntry, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_audit_logs(
    state: web::Data<PrimaryAppState>,
    page: web::Query<LimitQuery>,
    query: web::Query<audit::AuditLogFilterQuery>,
    sort: web::Query<AdminAuditLogSortQuery>,
    cursor: web::Query<SortValueIdCursorQuery>,
) -> Result<HttpResponse> {
    let filters = audit::AuditLogFilters::from_query(&query);
    let cursor = cursor.cursor("audit log")?;
    let page = audit::query(
        state.get_ref(),
        filters,
        page.limit_or(50, aster_forge_audit::PAGE_LIMIT_MAX),
        cursor,
        sort.sort_by(),
        sort.sort_order(),
    )
    .await?;

    Ok(HttpResponse::Ok().json(crate::api::response::success(page)))
}

/// Streams system audit log entries as a UTF-8 CSV export, capped at 100000 rows.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/audit-logs/export",
    tag = "admin",
    operation_id = "export_audit_logs",
    params(audit::AuditLogFilterQuery, AdminAuditLogSortQuery),
    responses(
        (status = 200, description = "UTF-8 CSV stream with at most 100000 audit rows", content_type = "text/csv"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 507, description = "The 100000-row export limit was exceeded"),
    ),
    security(("bearer" = [])),
)]
pub async fn export_audit_logs(
    state: web::Data<PrimaryAppState>,
    query: web::Query<audit::AuditLogFilterQuery>,
    sort: web::Query<AdminAuditLogSortQuery>,
) -> Result<HttpResponse> {
    let export = audit::prepare_csv_export(
        state.get_ref().clone(),
        audit::AuditExportKind::System,
        audit::AuditLogFilters::from_query(&query),
        sort.sort_by(),
        sort.sort_order(),
    )
    .await?;
    Ok(crate::api::routes::audit_csv::response(export))
}
