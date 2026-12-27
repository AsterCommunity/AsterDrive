//! 管理员 API 路由：`config`。

use crate::api::dto::admin::{ExecuteConfigActionReq, ExecuteConfigActionResp, SetConfigReq};
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{mail::template as mail_template, ops::audit, ops::config};
use actix_web::{HttpRequest, HttpResponse, web};
use crate::api::pagination::IdCursorQuery;
use aster_forge_api::LimitQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, IdCursor};

/// Lists system config entries with pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/config",
    tag = "admin",
    operation_id = "list_config",
    params(LimitQuery, IdCursorQuery),
    responses(
        (status = 200, description = "List config entries", body = inline(ApiResponse<CursorPage<config::SystemConfig, IdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_config(
    state: web::Data<PrimaryAppState>,
    query: web::Query<LimitQuery>,
    cursor: web::Query<IdCursorQuery>,
) -> Result<HttpResponse> {
    let limit = query.limit_or(50, 100);
    let after_id = cursor.cursor("config")?;
    let configs = config::list_paginated(state.get_ref(), limit, after_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(configs)))
}

/// Returns the schema describing all known config keys and their value constraints.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/config/schema",
    tag = "admin",
    operation_id = "config_schema",
    responses(
        (status = 200, description = "Config schema", body = ApiResponse<Vec<config::ConfigSchemaItem>>),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn config_schema() -> Result<HttpResponse> {
    let schema = config::get_schema();
    Ok(HttpResponse::Ok().json(crate::api::response::success(schema)))
}

/// Returns the mail template variables available for use in notification templates.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/config/template-variables",
    tag = "admin",
    operation_id = "config_template_variables",
    responses(
        (status = 200, description = "Template variables", body = ApiResponse<Vec<aster_forge_mail::TemplateVariableGroup>>),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn config_template_variables() -> Result<HttpResponse> {
    let groups = mail_template::template_variable_groups()?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(groups)))
}

/// Returns the configured and effective media processing runtime status.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/config/media-processing-status",
    tag = "admin",
    operation_id = "get_media_processing_runtime_status",
    responses(
        (status = 200, description = "Configured and effective media processor status", body = inline(ApiResponse<crate::config::media_processing::MediaProcessingRuntimeStatus>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_media_processing_runtime_status(
    state: web::Data<PrimaryAppState>,
) -> Result<HttpResponse> {
    let status = config::get_media_processing_runtime_status(state.get_ref());
    Ok(HttpResponse::Ok().json(crate::api::response::success(status)))
}

/// Returns a single config entry by key.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/config/{key}",
    tag = "admin",
    operation_id = "get_config",
    params(("key" = String, Path, description = "Config key")),
    responses(
        (status = 200, description = "Config entry", body = inline(ApiResponse<config::SystemConfig>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Config key not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_config(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let config = config::get_by_key(state.get_ref(), &path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(config)))
}

/// Sets a config value with visibility and writes an audit trail entry.
#[aster_forge_api_docs_macros::path(
    put,
    path = "/api/v1/admin/config/{key}",
    tag = "admin",
    operation_id = "set_config",
    params(("key" = String, Path, description = "Config key")),
    request_body = SetConfigReq,
    responses(
        (status = 200, description = "Config value set", body = inline(ApiResponse<config::SystemConfig>)),
        (status = 400, description = "Invalid request"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn set_config(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<crate::services::auth::local::Claims>,
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Json<SetConfigReq>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let config = config::set_with_audit_and_visibility(
        state.get_ref(),
        &path,
        &body.value,
        body.visibility,
        claims.user_id,
        &ctx,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(config)))
}

/// Deletes a config entry by key and writes an audit trail entry.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/admin/config/{key}",
    tag = "admin",
    operation_id = "delete_config",
    params(("key" = String, Path, description = "Config key")),
    responses(
        (status = 200, description = "Config entry deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Config key not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_config(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<crate::services::auth::local::Claims>,
    req: HttpRequest,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    config::delete_with_audit(state.get_ref(), &path, &ctx).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Executes a config action (e.g. sending a test mail) for the given config key.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/config/{key}/action",
    tag = "admin",
    operation_id = "execute_config_action",
    params(("key" = String, Path, description = "Config action target key")),
    request_body = ExecuteConfigActionReq,
    responses(
        (status = 200, description = "Config action executed", body = inline(ApiResponse<ExecuteConfigActionResp>)),
        (status = 400, description = "Invalid request"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Config action target not found"),
        (status = 503, description = "Mail service unavailable"),
    ),
    security(("bearer" = [])),
)]
pub async fn execute_config_action(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<crate::services::auth::local::Claims>,
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Json<ExecuteConfigActionReq>,
) -> Result<HttpResponse> {
    crate::api::dto::validate_request(&*body)?;
    let key = path.into_inner();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let action_result = config::execute_action_with_audit(
        state.get_ref(),
        config::ExecuteConfigActionInput {
            key: &key,
            action: body.action,
            actor_user_id: claims.user_id,
            draft_values: body.draft_values.as_ref(),
            target_email: body.target_email.as_deref(),
            value: body.value.as_deref(),
            discovery_url: body.discovery_url.as_deref(),
        },
        &ctx,
    )
    .await?;

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(ExecuteConfigActionResp {
            message: action_result.message,
            value: action_result.value,
        })),
    )
}
