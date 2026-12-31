//! 认证 API 路由：`passkeys`。

use super::{
    PasskeyLoginFinishReq, PasskeyLoginStartReq, PasskeyRegisterFinishReq, PasskeyRegisterStartReq,
    PatchPasskeyReq,
};
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use crate::services::{
    auth::local::{
        self, Claims, RequestClient, SessionDelivery, check_source, wants_bearer_tokens,
    },
    auth::passkey,
};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_auth::browser::RequestSourceMode;
use serde_json::json;

/// Lists the passkeys registered by the current user.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/passkeys",
    tag = "auth",
    operation_id = "list_passkeys",
    responses(
        (status = 200, description = "Registered passkeys for current user", body = inline(ApiResponse<Vec<passkey::PasskeyInfo>>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_passkeys(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let items = passkey::list_passkeys(state.get_ref(), claims.user_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(items)))
}

/// Starts passkey registration and returns the WebAuthn creation challenge.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/passkeys/register/start",
    tag = "auth",
    operation_id = "start_passkey_registration",
    request_body = PasskeyRegisterStartReq,
    responses(
        (status = 200, description = "Passkey registration challenge", body = inline(ApiResponse<passkey::PasskeyRegisterStartResp>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn start_registration(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    body: web::Json<PasskeyRegisterStartReq>,
) -> Result<HttpResponse> {
    let resp =
        passkey::start_registration(state.get_ref(), claims.user_id, body.name.as_deref()).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
}

/// Completes passkey registration by verifying the WebAuthn credential, stores the
/// passkey, and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/passkeys/register/finish",
    tag = "auth",
    operation_id = "finish_passkey_registration",
    request_body = PasskeyRegisterFinishReq,
    responses(
        (status = 200, description = "Passkey registered", body = inline(ApiResponse<passkey::PasskeyInfo>)),
        (status = 400, description = "Invalid passkey registration"),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "`auth.recent_sign_in_required`: signed in too long ago, confirm it's you (`/auth/reverify`) and repeat"),
    ),
    security(("bearer" = [])),
)]
pub async fn finish_registration(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    body: web::Json<PasskeyRegisterFinishReq>,
) -> Result<HttpResponse> {
    let proof = local::current_session_proof(state.get_ref(), &req).await?;
    let passkey = passkey::finish_registration(
        state.get_ref(),
        &proof,
        &body.flow_id,
        body.credential.clone(),
        body.name.as_deref(),
    )
    .await?;
    let ctx = AuditContext::from_request(&req, &claims);
    let details = passkey_info_audit_details(&passkey);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserPasskeyRegister,
        crate::services::ops::audit::AuditEntityType::Passkey,
        Some(passkey.id),
        Some(&passkey.name),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(passkey)))
}

/// Renames a passkey owned by the current user and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    patch,
    path = "/api/v1/auth/passkeys/{id}",
    tag = "auth",
    operation_id = "rename_passkey",
    params(("id" = i64, Path, description = "Passkey ID")),
    request_body = PatchPasskeyReq,
    responses(
        (status = 200, description = "Passkey renamed", body = inline(ApiResponse<passkey::PasskeyInfo>)),
        (status = 400, description = "Invalid passkey name"),
        (status = 401, description = "Not authenticated"),
        (status = 404, description = "Passkey not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn rename_passkey(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    body: web::Json<PatchPasskeyReq>,
) -> Result<HttpResponse> {
    let id = path.into_inner();
    let outcome = passkey::rename_passkey(state.get_ref(), claims.user_id, id, &body.name).await?;
    let ctx = AuditContext::from_request(&req, &claims);
    let details = json!({
        "passkey_id": outcome.passkey.id,
        "previous_name": &outcome.previous_name,
        "next_name": &outcome.passkey.name,
        "backup_eligible": outcome.passkey.backup_eligible,
        "backed_up": outcome.passkey.backed_up,
    });
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserPasskeyRename,
        crate::services::ops::audit::AuditEntityType::Passkey,
        Some(outcome.passkey.id),
        Some(&outcome.passkey.name),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::success(outcome.passkey)))
}

/// Deletes a passkey owned by the current user and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/auth/passkeys/{id}",
    tag = "auth",
    operation_id = "delete_passkey",
    params(("id" = i64, Path, description = "Passkey ID")),
    responses(
        (status = 200, description = "Passkey deleted"),
        (status = 401, description = "Not authenticated"),
        (status = 404, description = "Passkey not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_passkey(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let id = path.into_inner();
    let passkey = passkey::delete_passkey(state.get_ref(), claims.user_id, id).await?;
    let passkey_name = passkey.name.clone();
    let ctx = AuditContext::from_request(&req, &claims);
    let details = json!({
        "passkey_id": passkey.id,
        "name": &passkey.name,
        "backup_eligible": passkey.backup_eligible,
        "backed_up": passkey.backed_up,
        "last_used_at": passkey.last_used_at,
    });
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserPasskeyDelete,
        crate::services::ops::audit::AuditEntityType::Passkey,
        Some(id),
        Some(&passkey_name),
        || Some(details.clone()),
    )
    .await;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Starts passkey login and returns the WebAuthn request challenge; conditional mode
/// targets autofill (username-less) flows.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/passkeys/login/start",
    tag = "auth",
    operation_id = "start_passkey_login",
    request_body = PasskeyLoginStartReq,
    responses(
        (status = 200, description = "Passkey login challenge", body = inline(ApiResponse<passkey::PasskeyLoginStartResp>)),
        (status = 401, description = "Invalid credentials"),
        (status = 403, description = "Passkey login is disabled by administrator policy"),
    ),
)]
pub async fn start_login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<PasskeyLoginStartReq>,
) -> Result<HttpResponse> {
    passkey::validate_login_start(state.get_ref())?;
    drop(check_source(
        state.get_ref(),
        &req,
        RequestSourceMode::Required,
    )?);
    let resp = passkey::start_login(state.get_ref(), body.conditional.unwrap_or(false)).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
}

/// Completes passkey login by verifying the WebAuthn assertion, sets the session
/// tokens in HttpOnly cookies, and records the login in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/passkeys/login/finish",
    tag = "auth",
    operation_id = "finish_passkey_login",
    request_body = PasskeyLoginFinishReq,
    responses(
        (status = 200, description = "Passkey login successful, a restricted session, or an MFA challenge; tokens set in HttpOnly cookies", body = inline(ApiResponse<super::LoginResponse>)),
        (status = 401, description = "Invalid credentials"),
        (status = 403, description = "Passkey login is disabled by administrator policy"),
    ),
)]
pub async fn finish_login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<PasskeyLoginFinishReq>,
) -> Result<HttpResponse> {
    let checked = check_source(
        state.get_ref(),
        &req,
        RequestSourceMode::OptionalWhenPresent,
    )?;
    let delivery = if wants_bearer_tokens(&req) {
        SessionDelivery::Bearer
    } else {
        SessionDelivery::Browser(checked)
    };
    let audit_info = AuditRequestInfo::from_request(&req);
    let client = RequestClient::of(&req)?;
    let result = passkey::finish_login_for_request(
        state.get_ref(),
        &body.flow_id,
        body.credential.clone(),
        delivery,
        &client,
        &audit_info,
    )
    .await?;
    let user_id = match &result.outcome {
        local::PasswordLoginOutcome::SignedIn(session) => session.account_id(),
        local::PasswordLoginOutcome::MfaRequired(pending) => pending.user_id,
        local::PasswordLoginOutcome::Backoff { .. } => 0,
    };
    let audit_ctx = audit_info.to_context(user_id);
    let details = json!({
        "passkey_id": result.passkey_id,
        "name": &result.passkey_name,
    });
    audit::log_with_details(
        state.get_ref(),
        &audit_ctx,
        audit::AuditAction::UserPasskeyLogin,
        audit::AuditEntityType::Passkey,
        Some(result.passkey_id),
        Some(&result.passkey_name),
        || Some(details.clone()),
    )
    .await;

    super::session::login_completion_response(state.get_ref(), &req, result.outcome)
}

fn passkey_info_audit_details(passkey: &passkey::PasskeyInfo) -> serde_json::Value {
    json!({
        "passkey_id": passkey.id,
        "name": &passkey.name,
        "backup_eligible": passkey.backup_eligible,
        "backed_up": passkey.backed_up,
        "sign_count": passkey.sign_count,
        "last_used_at": passkey.last_used_at,
    })
}
