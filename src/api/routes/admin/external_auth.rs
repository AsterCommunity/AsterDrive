//! 管理员 API 路由：`external-auth`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::auth::external::{
    self as external, AdminExternalAuthProviderInfo, CreateExternalAuthProviderInput,
    ExternalAuthProviderAuditDetails, ExternalAuthProviderTestParamsInput,
    ExternalAuthRequestOrigin, UpdateExternalAuthProviderInput,
};
use crate::services::auth::local::Claims;
use crate::services::ops::audit;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::{LimitQuery, parse_string_id_cursor};
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::{CursorPage, StringIdCursor};
#[cfg(feature = "openapi")]
use aster_forge_external_auth::provider::ExternalAuthProviderTestResult;
use serde::{Deserialize, Serialize};

fn request_origin(req: &HttpRequest) -> ExternalAuthRequestOrigin {
    let connection = req.connection_info();
    ExternalAuthRequestOrigin {
        scheme: connection.scheme().to_string(),
        host: connection.host().to_string(),
    }
}

fn external_auth_provider_audit_details(
    provider: &AdminExternalAuthProviderInfo,
) -> Option<serde_json::Value> {
    audit::details(ExternalAuthProviderAuditDetails {
        key: &provider.key,
        callback_mode: provider.callback_mode,
        icon_url: provider.icon_url.as_deref(),
        issuer_url: provider.issuer_url.as_deref(),
        enabled: provider.enabled,
        auto_provision_enabled: provider.auto_provision_enabled,
        auto_link_verified_email_enabled: provider.auto_link_verified_email_enabled,
        require_email_verified: provider.require_email_verified,
    })
}

#[derive(Serialize)]
struct ExternalAuthProviderTestParamsAuditDetails<'a> {
    provider_kind: &'a str,
    key: &'a str,
    success: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(utoipa::IntoParams, utoipa::ToSchema)
)]
/// Cursor query for paginating external auth providers.
pub struct AdminExternalAuthProviderCursorQuery {
    /// Resume listing after providers ordered at or after this display name.
    pub after_display_name: Option<String>,
    /// Tiebreaker provider ID for entries sharing the same display name.
    pub after_id: Option<i64>,
}

/// Lists configured external auth providers with cursor pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/external-auth/providers",
    tag = "admin",
    operation_id = "admin_list_external_auth_providers",
    params(LimitQuery, AdminExternalAuthProviderCursorQuery),
    responses(
        (status = 200, description = "External auth providers", body = inline(ApiResponse<CursorPage<external::AdminExternalAuthProviderInfo, StringIdCursor>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_external_auth_providers(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    page: web::Query<LimitQuery>,
    cursor: web::Query<AdminExternalAuthProviderCursorQuery>,
) -> Result<HttpResponse> {
    let after = parse_string_id_cursor(
        cursor.after_display_name.clone(),
        cursor.after_id,
        "external auth provider",
    )?;
    let providers = external::list_admin_providers(
        state.get_ref(),
        request_origin(&req),
        page.limit_or(50, 100),
        after,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(providers)))
}

/// Lists the external auth provider kinds supported by this deployment, including
/// their configuration requirements and callback URLs derived from the request origin.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/external-auth/provider-kinds",
    tag = "admin",
    operation_id = "admin_list_external_auth_provider_kinds",
    responses(
        (status = 200, description = "Supported external auth provider kinds", body = inline(ApiResponse<Vec<external::ExternalAuthProviderKindInfo>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_external_auth_provider_kinds(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let kinds = external::list_provider_kinds_with_origin(state.get_ref(), request_origin(&req))?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(kinds)))
}

/// Creates an external auth provider and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/external-auth/providers",
    tag = "admin",
    operation_id = "admin_create_external_auth_provider",
    request_body = CreateExternalAuthProviderInput,
    responses(
        (status = 201, description = "External auth provider created", body = inline(ApiResponse<external::AdminExternalAuthProviderInfo>)),
        (status = 400, description = "Invalid provider configuration"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn create_external_auth_provider(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateExternalAuthProviderInput>,
) -> Result<HttpResponse> {
    let provider =
        external::create_provider(state.get_ref(), request_origin(&req), body.into_inner()).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminCreateExternalAuthProvider,
        crate::services::ops::audit::AuditEntityType::ExternalAuthProvider,
        Some(provider.id),
        Some(&provider.key),
        || external_auth_provider_audit_details(&provider),
    )
    .await;
    Ok(HttpResponse::Created().json(crate::api::response::success(provider)))
}

/// Returns a single external auth provider by ID.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/admin/external-auth/providers/{id}",
    tag = "admin",
    operation_id = "admin_get_external_auth_provider",
    params(("id" = i64, Path, description = "External auth provider ID")),
    responses(
        (status = 200, description = "External auth provider", body = inline(ApiResponse<external::AdminExternalAuthProviderInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "External auth provider not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn get_external_auth_provider(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let provider =
        external::get_admin_provider(state.get_ref(), request_origin(&req), *path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(provider)))
}

/// Updates an external auth provider and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/admin/external-auth/providers/{id}",
    tag = "admin",
    operation_id = "admin_update_external_auth_provider",
    params(("id" = i64, Path, description = "External auth provider ID")),
    request_body = UpdateExternalAuthProviderInput,
    responses(
        (status = 200, description = "External auth provider updated", body = inline(ApiResponse<external::AdminExternalAuthProviderInfo>)),
        (status = 400, description = "Invalid provider configuration"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "External auth provider not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn update_external_auth_provider(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<UpdateExternalAuthProviderInput>,
) -> Result<HttpResponse> {
    let provider = external::update_provider(
        state.get_ref(),
        request_origin(&req),
        *path,
        body.into_inner(),
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminUpdateExternalAuthProvider,
        crate::services::ops::audit::AuditEntityType::ExternalAuthProvider,
        Some(provider.id),
        Some(&provider.key),
        || external_auth_provider_audit_details(&provider),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(provider)))
}

/// Deletes an external auth provider and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/admin/external-auth/providers/{id}",
    tag = "admin",
    operation_id = "admin_delete_external_auth_provider",
    params(("id" = i64, Path, description = "External auth provider ID")),
    responses(
        (status = 200, description = "External auth provider deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "External auth provider not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_external_auth_provider(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let provider =
        external::get_admin_provider(state.get_ref(), request_origin(&req), *path).await?;
    external::delete_provider(state.get_ref(), *path).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminDeleteExternalAuthProvider,
        crate::services::ops::audit::AuditEntityType::ExternalAuthProvider,
        Some(provider.id),
        Some(&provider.key),
        || external_auth_provider_audit_details(&provider),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Tests draft provider parameters (before saving) by running OIDC discovery against
/// the given settings, and records the attempt in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/external-auth/providers/test",
    tag = "admin",
    operation_id = "admin_test_external_auth_provider_params",
    request_body = ExternalAuthProviderTestParamsInput,
    responses(
        (status = 200, description = "External auth provider parameters tested", body = inline(ApiResponse<ExternalAuthProviderTestResult>)),
        (status = 400, description = "Discovery failed"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
    ),
    security(("bearer" = [])),
)]
pub async fn test_external_auth_provider_params(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<ExternalAuthProviderTestParamsInput>,
) -> Result<HttpResponse> {
    let input = body.into_inner();
    let provider_kind = input.provider_kind.as_str();
    let registry = req
        .app_data::<web::Data<aster_forge_external_auth::provider::ExternalAuthProviderRegistry>>()
        .map(|data| data.get_ref())
        .unwrap_or_else(|| aster_forge_external_auth::provider::default_registry());
    let result = external::test_provider_params(state.get_ref(), registry, input).await;
    let success = result.is_ok();
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminTestExternalAuthProvider,
        crate::services::ops::audit::AuditEntityType::ExternalAuthProvider,
        None,
        Some("draft"),
        || {
            audit::details(ExternalAuthProviderTestParamsAuditDetails {
                provider_kind,
                key: "draft",
                success,
            })
        },
    )
    .await;
    let result = result?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(result)))
}

/// Tests a saved external auth provider by running OIDC discovery against its stored
/// settings, and records the attempt in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/admin/external-auth/providers/{id}/test",
    tag = "admin",
    operation_id = "admin_test_external_auth_provider",
    params(("id" = i64, Path, description = "External auth provider ID")),
    responses(
        (status = 200, description = "External auth provider tested", body = inline(ApiResponse<ExternalAuthProviderTestResult>)),
        (status = 400, description = "Discovery failed"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "External auth provider not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn test_external_auth_provider(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let provider =
        external::get_admin_provider(state.get_ref(), request_origin(&req), *path).await?;
    let registry = req
        .app_data::<web::Data<aster_forge_external_auth::provider::ExternalAuthProviderRegistry>>()
        .map(|data| data.get_ref())
        .unwrap_or_else(|| aster_forge_external_auth::provider::default_registry());
    let result = external::test_provider(state.get_ref(), registry, *path).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::AdminTestExternalAuthProvider,
        crate::services::ops::audit::AuditEntityType::ExternalAuthProvider,
        Some(provider.id),
        Some(&provider.key),
        || external_auth_provider_audit_details(&provider),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(result)))
}
