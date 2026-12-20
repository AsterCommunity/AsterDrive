//! API 路由：`webdav_accounts`。

use crate::api::dto::validate_request;
use crate::api::dto::webdav::{
    CreateWebdavAccountReq, PatchWebdavAccountReq, SetWebdavAccessModeReq, TestConnectionReq,
    WebdavSettingsInfo,
};
use crate::api::middleware::auth::JwtAuth;
use crate::api::middleware::rate_limit;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::config::site_url;
use crate::config::{NetworkTrustConfig, RateLimitConfig};
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::{
    auth::local::Claims, ops::audit, webdav::account, workspace::scope::WorkspaceStorageScope,
};
use actix_web::middleware::Condition;
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_api::LimitOffsetQuery;
#[cfg(all(debug_assertions, feature = "openapi"))]
use aster_forge_api::OffsetPage;
use aster_forge_middleware::actix::rate_limit::RateLimit;
use serde_json::json;

/// Builds the `/api/v1/webdav-accounts` route scope behind JWT auth; credential
/// testing uses the stricter auth-tier rate limit.
pub fn routes(
    rl: &RateLimitConfig,
    network_trust: &NetworkTrustConfig,
) -> impl actix_web::dev::HttpServiceFactory + use<> {
    let api_limiter = rate_limit::build_rate_limit(&rl.api, &network_trust.trusted_proxies);
    let auth_limiter = rate_limit::build_rate_limit(&rl.auth, &network_trust.trusted_proxies);

    web::scope("/webdav-accounts")
        .wrap(JwtAuth)
        .service(
            web::resource("")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&api_limiter)))
                .route(web::get().to(list_accounts))
                .route(web::post().to(create_account)),
        )
        .service(
            web::resource("/settings")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&api_limiter)))
                .route(web::get().to(get_settings)),
        )
        .service(
            web::resource("/test")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&auth_limiter)))
                .route(web::post().to(test_connection)),
        )
        .service(
            web::resource("/{id}")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&api_limiter)))
                .route(web::patch().to(update_account))
                .route(web::delete().to(delete_account)),
        )
        .service(
            web::resource("/{id}/toggle")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&api_limiter)))
                .route(web::post().to(toggle_account)),
        )
        .service(
            web::resource("/{id}/access-mode")
                .wrap(Condition::new(rl.enabled, RateLimit::new(&api_limiter)))
                .route(web::post().to(set_account_access_mode)),
        )
}

/// Returns the current user's WebDAV settings: the URL prefix and the absolute
/// endpoint derived from the request origin.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/webdav-accounts/settings",
    tag = "webdav",
    operation_id = "get_webdav_settings",
    responses(
        (status = 200, description = "Current WebDAV settings for the signed-in user", body = inline(ApiResponse<WebdavSettingsInfo>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn get_settings(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let endpoint_path = if state.config().webdav.prefix == "/" {
        "/".to_string()
    } else {
        format!("{}/", state.config().webdav.prefix.trim_end_matches('/'))
    };
    let conn = req.connection_info();

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(WebdavSettingsInfo {
            prefix: state.config().webdav.prefix.clone(),
            endpoint: site_url::public_app_url_or_path_for_request(
                state.get_ref().runtime_config(),
                &endpoint_path,
                conn.scheme(),
                conn.host(),
            ),
        })),
    )
}

/// Lists the current user's WebDAV accounts with pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/webdav-accounts",
    tag = "webdav",
    operation_id = "list_webdav_accounts",
    params(LimitOffsetQuery),
    responses(
        (status = 200, description = "WebDAV accounts", body = inline(ApiResponse<OffsetPage<account::WebdavAccountInfo>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn list_accounts(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    query: web::Query<LimitOffsetQuery>,
) -> Result<HttpResponse> {
    let accounts = account::list_paginated(
        state.get_ref(),
        claims.user_id,
        query.limit_or(50, 100),
        query.offset(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(accounts)))
}

/// Creates a WebDAV account for the current user; the generated password is shown
/// once in the response and never stored in plaintext.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/webdav-accounts",
    tag = "webdav",
    operation_id = "create_webdav_account",
    request_body = CreateWebdavAccountReq,
    responses(
        (status = 201, description = "Account created (password shown once)", body = inline(ApiResponse<account::WebdavAccountCreated>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn create_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    body: web::Json<CreateWebdavAccountReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let result = account::create(
        state.get_ref(),
        claims.user_id,
        &body.username,
        body.password.as_deref(),
        body.root_folder_id,
        body.access_mode
            .unwrap_or(aster_drive_model::types::WebdavAccessMode::ReadWrite),
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let details = webdav_created_audit_details(&result, body.root_folder_id);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::WebdavAccountCreate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(result.id),
        Some(&result.username),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Created().json(crate::api::response::success(result)))
}

/// Path parameters for team WebDAV account collection routes.
#[derive(Debug, serde::Deserialize)]
pub struct TeamWebdavAccountPath {
    /// Team workspace the accounts belong to.
    pub team_id: i64,
}

/// Path parameters for team WebDAV account item routes.
#[derive(Debug, serde::Deserialize)]
pub struct TeamWebdavAccountIdPath {
    /// Team workspace the account belongs to.
    pub team_id: i64,
    /// WebDAV account ID within the team.
    pub account_id: i64,
}

/// Lists a team's WebDAV accounts with pagination.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/teams/{team_id}/webdav-accounts",
    tag = "webdav",
    operation_id = "list_team_webdav_accounts",
    params(("team_id" = i64, Path, description = "Team ID"), LimitOffsetQuery),
    responses(
        (status = 200, description = "Team WebDAV accounts", body = inline(ApiResponse<OffsetPage<account::WebdavAccountInfo>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn list_team_accounts(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    path: web::Path<TeamWebdavAccountPath>,
    query: web::Query<LimitOffsetQuery>,
) -> Result<HttpResponse> {
    let accounts = account::list_team_paginated(
        state.get_ref(),
        claims.user_id,
        path.team_id,
        query.limit_or(50, 100),
        query.offset(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(accounts)))
}

/// Creates a WebDAV account scoped to a team workspace.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/webdav-accounts",
    tag = "webdav",
    operation_id = "create_team_webdav_account",
    params(("team_id" = i64, Path, description = "Team ID")),
    request_body = CreateWebdavAccountReq,
    responses(
        (status = 201, description = "Team WebDAV account created", body = inline(ApiResponse<account::WebdavAccountCreated>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn create_team_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<TeamWebdavAccountPath>,
    body: web::Json<CreateWebdavAccountReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let result = account::create_for_team(
        state.get_ref(),
        claims.user_id,
        path.team_id,
        &body.username,
        body.password.as_deref(),
        body.root_folder_id,
        body.access_mode
            .unwrap_or(aster_drive_model::types::WebdavAccessMode::ReadWrite),
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    let details = webdav_created_audit_details(&result, body.root_folder_id);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::TeamWebdavAccountCreate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(result.id),
        Some(&result.username),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Created().json(crate::api::response::success(result)))
}

/// Deletes a team WebDAV account and records the action in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/teams/{team_id}/webdav-accounts/{account_id}",
    tag = "webdav",
    operation_id = "delete_team_webdav_account",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("account_id" = i64, Path, description = "Account ID"),
    ),
    responses(
        (status = 200, description = "Team WebDAV account deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_team_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<TeamWebdavAccountIdPath>,
) -> Result<HttpResponse> {
    let account = account::delete_for_team(
        state.get_ref(),
        path.account_id,
        claims.user_id,
        path.team_id,
    )
    .await?;
    let details = webdav_account_audit_details(&account);
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::TeamWebdavAccountDelete,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(path.account_id),
        Some(&account.username),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Toggles a team WebDAV account's active state and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/webdav-accounts/{account_id}/toggle",
    tag = "webdav",
    operation_id = "toggle_team_webdav_account",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("account_id" = i64, Path, description = "Account ID"),
    ),
    responses(
        (status = 200, description = "Team WebDAV account toggled", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn toggle_team_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<TeamWebdavAccountIdPath>,
) -> Result<HttpResponse> {
    let account = account::toggle_team_active(
        state.get_ref(),
        path.account_id,
        claims.user_id,
        path.team_id,
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::TeamWebdavAccountToggle,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(account.id),
        Some(&account.username),
        || {
            audit::details(serde_json::json!({
                "team_id": path.team_id,
                "is_active": account.is_active,
            }))
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(account)))
}

/// Updates a team WebDAV account's access mode and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/teams/{team_id}/webdav-accounts/{account_id}/access-mode",
    tag = "webdav",
    operation_id = "set_team_webdav_account_access_mode",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("account_id" = i64, Path, description = "Account ID"),
    ),
    request_body = SetWebdavAccessModeReq,
    responses(
        (status = 200, description = "Access mode updated", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn set_team_account_access_mode(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<TeamWebdavAccountIdPath>,
    body: web::Json<SetWebdavAccessModeReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let account = account::set_team_access_mode(
        state.get_ref(),
        path.account_id,
        claims.user_id,
        path.team_id,
        body.access_mode,
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::TeamWebdavAccountAccessModeUpdate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(account.id),
        Some(&account.username),
        || {
            audit::details(serde_json::json!({
                "team_id": path.team_id,
                "access_mode": account.access_mode,
            }))
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(account)))
}

/// Updates a team WebDAV account's access scope and/or access mode and records
/// the change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/teams/{team_id}/webdav-accounts/{account_id}",
    tag = "webdav",
    operation_id = "update_team_webdav_account",
    params(
        ("team_id" = i64, Path, description = "Team ID"),
        ("account_id" = i64, Path, description = "Account ID"),
    ),
    request_body = PatchWebdavAccountReq,
    responses(
        (status = 200, description = "Team WebDAV account updated", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn update_team_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<TeamWebdavAccountIdPath>,
    body: web::Json<PatchWebdavAccountReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let req_body = body.into_inner();
    let result = account::update(
        state.get_ref(),
        path.account_id,
        WorkspaceStorageScope::Team {
            team_id: path.team_id,
            actor_user_id: claims.user_id,
        },
        req_body.root_folder_id,
        req_body.access_mode,
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::TeamWebdavAccountUpdate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(result.account.id),
        Some(&result.account.username),
        || Some(webdav_updated_audit_details(&result)),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(result.account)))
}

/// Deletes one of the current user's WebDAV accounts and records the action in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/webdav-accounts/{id}",
    tag = "webdav",
    operation_id = "delete_webdav_account",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 200, description = "Account deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let account = account::delete(state.get_ref(), *path, claims.user_id).await?;
    let details = webdav_account_audit_details(&account);
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::WebdavAccountDelete,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(*path),
        Some(&account.username),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Toggles one of the current user's WebDAV accounts between active and inactive,
/// and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/webdav-accounts/{id}/toggle",
    tag = "webdav",
    operation_id = "toggle_webdav_account",
    params(("id" = i64, Path, description = "Account ID")),
    responses(
        (status = 200, description = "Account toggled", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn toggle_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let account = account::toggle_active(state.get_ref(), *path, claims.user_id).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::WebdavAccountToggle,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(account.id),
        Some(&account.username),
        || {
            audit::details(serde_json::json!({
                "is_active": account.is_active,
            }))
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(account)))
}

/// Updates one of the current user's WebDAV accounts' access mode and records
/// the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/webdav-accounts/{id}/access-mode",
    tag = "webdav",
    operation_id = "set_webdav_account_access_mode",
    params(("id" = i64, Path, description = "Account ID")),
    request_body = SetWebdavAccessModeReq,
    responses(
        (status = 200, description = "Access mode updated", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn set_account_access_mode(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<SetWebdavAccessModeReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let account =
        account::set_access_mode(state.get_ref(), *path, claims.user_id, body.access_mode).await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::WebdavAccountAccessModeUpdate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(account.id),
        Some(&account.username),
        || {
            audit::details(serde_json::json!({
                "access_mode": account.access_mode,
            }))
        },
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(account)))
}

/// Updates one of the current user's WebDAV accounts' access scope and/or
/// access mode and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/webdav-accounts/{id}",
    tag = "webdav",
    operation_id = "update_webdav_account",
    params(("id" = i64, Path, description = "Account ID")),
    request_body = PatchWebdavAccountReq,
    responses(
        (status = 200, description = "Account updated", body = inline(ApiResponse<account::WebdavAccount>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 403, description = "Forbidden"),
        (status = 404, description = crate::api::constants::OPENAPI_NOT_FOUND),
    ),
    security(("bearer" = [])),
)]
pub async fn update_account(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    req: HttpRequest,
    path: web::Path<i64>,
    body: web::Json<PatchWebdavAccountReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    let req_body = body.into_inner();
    let result = account::update(
        state.get_ref(),
        *path,
        WorkspaceStorageScope::Personal {
            user_id: claims.user_id,
        },
        req_body.root_folder_id,
        req_body.access_mode,
    )
    .await?;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::WebdavAccountUpdate,
        crate::services::ops::audit::AuditEntityType::WebdavAccount,
        Some(result.account.id),
        Some(&result.account.username),
        || Some(webdav_updated_audit_details(&result)),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(result.account)))
}

/// Tests WebDAV credentials without creating an account.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/webdav-accounts/test",
    tag = "webdav",
    operation_id = "test_webdav_connection",
    request_body = TestConnectionReq,
    responses(
        (status = 200, description = "Connection successful"),
        (status = 401, description = "Invalid credentials"),
    ),
    security(("bearer" = [])),
)]
pub async fn test_connection(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    body: web::Json<TestConnectionReq>,
) -> Result<HttpResponse> {
    validate_request(&*body)?;
    account::test_credentials(
        state.get_ref(),
        claims.user_id,
        &body.username,
        &body.password,
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

fn webdav_created_audit_details(
    account: &account::WebdavAccountCreated,
    root_folder_id: Option<i64>,
) -> serde_json::Value {
    json!({
        "username": &account.username,
        "team_id": account.team_id,
        "root_folder_id": root_folder_id,
        "root_folder_path": account.root_folder_path.as_deref(),
        "access_mode": account.access_mode,
        "is_active": true,
    })
}

fn webdav_account_audit_details(account: &account::WebdavAccount) -> serde_json::Value {
    json!({
        "username": &account.username,
        "team_id": account.team_id,
        "root_folder_id": account.root_folder_id,
        "access_mode": account.access_mode,
        "is_active": account.is_active,
    })
}

fn webdav_updated_audit_details(result: &account::WebdavAccountUpdateResult) -> serde_json::Value {
    let mut details = json!({
        "old_root_folder_id": result.old_root_folder_id,
        "old_root_folder_path": result.old_root_folder_path.as_deref(),
        "new_root_folder_id": result.account.root_folder_id,
        "new_root_folder_path": result.new_root_folder_path.as_deref(),
        "old_access_mode": result.old_access_mode,
        "new_access_mode": result.account.access_mode,
    });
    if let Some(team_id) = result.account.team_id {
        details["team_id"] = json!(team_id);
    }
    details
}
