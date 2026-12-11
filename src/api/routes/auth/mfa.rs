//! 认证 API 路由：`mfa`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::config::site_url;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::auth::local::Claims;
use crate::services::{auth::mfa, ops::audit};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_forge_middleware::actix::csrf::{self, RequestSourceMode};
use mfa::{MfaChallengeVerifyRequest, MfaEmailCodeSendRequest};

/// Verifies an MFA challenge code during login and, on success, sets the session
/// tokens in HttpOnly cookies.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/mfa/challenge/verify",
    tag = "auth",
    operation_id = "verify_mfa_challenge",
    request_body = MfaChallengeVerifyRequest,
    responses(
        (status = 200, description = "MFA challenge verified and tokens set in HttpOnly cookies", body = inline(ApiResponse<super::LoginResponse>)),
        (status = 401, description = "Invalid MFA flow or code"),
    ),
)]
pub async fn verify_challenge(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<MfaChallengeVerifyRequest>,
) -> Result<HttpResponse> {
    csrf::ensure_request_source_allowed(
        &req,
        &site_url::public_site_urls(state.get_ref().runtime_config()),
        RequestSourceMode::OptionalWhenPresent,
    )?;
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    let proof = req
        .cookie_0_18(&super::cookies::mfa_binding_cookie_name(&body.flow_token))
        .map(|c| c.value().to_string());
    let result = mfa::verify_challenge(
        state.get_ref(),
        &body.flow_token,
        body.method.clone().into(),
        &body.code,
        &audit_info,
        proof.as_deref(),
    )
    .await?;
    super::session::authenticated_login_response(
        state.get_ref(),
        &result.access_token,
        &result.refresh_token,
        result.password_change_required,
    )
}

/// Sends (or resends, subject to a cooldown) the MFA email verification code for an
/// active login challenge.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/mfa/challenge/email-code/send",
    tag = "auth",
    operation_id = "send_mfa_email_code",
    request_body = MfaEmailCodeSendRequest,
    responses(
        (status = 200, description = "MFA email code sent", body = inline(ApiResponse<mfa::MfaEmailCodeSendResponse>)),
        (status = 401, description = "Invalid MFA flow"),
        (status = 429, description = "Email code resend cooldown is still active"),
    ),
)]
pub async fn send_email_code(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<MfaEmailCodeSendRequest>,
) -> Result<HttpResponse> {
    csrf::ensure_request_source_allowed(
        &req,
        &site_url::public_site_urls(state.get_ref().runtime_config()),
        RequestSourceMode::OptionalWhenPresent,
    )?;
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    let proof = req
        .cookie_0_18(&super::cookies::mfa_binding_cookie_name(&body.flow_token))
        .map(|c| c.value().to_string());
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::send_email_code(
            state.get_ref(),
            &body.flow_token,
            &audit_info,
            proof.as_deref(),
        )
        .await?,
    )))
}

/// Returns the current user's MFA enrollment status and enrolled factors.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/mfa",
    tag = "auth",
    operation_id = "get_mfa_status",
    responses(
        (status = 200, description = "Current user's MFA status", body = inline(ApiResponse<mfa::MfaStatus>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn status(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::get_status(state.get_ref(), claims.user_id).await?,
    )))
}

/// Starts TOTP enrollment and returns the secret and provisioning URI to scan.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/mfa/totp/setup/start",
    tag = "auth",
    operation_id = "start_totp_setup",
    responses(
        (status = 200, description = "TOTP setup flow", body = inline(ApiResponse<mfa::TotpSetupStartResponse>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn start_totp_setup(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::start_totp_setup(state.get_ref(), claims.user_id).await?,
    )))
}

/// Completes TOTP enrollment by verifying a first code; on success enables TOTP MFA
/// and returns the one-time recovery codes.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/mfa/totp/setup/finish",
    tag = "auth",
    operation_id = "finish_totp_setup",
    request_body = mfa::TotpSetupFinishRequest,
    responses(
        (status = 200, description = "TOTP MFA enabled and recovery codes returned", body = inline(ApiResponse<mfa::TotpSetupFinishResponse>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn finish_totp_setup(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    body: web::Json<mfa::TotpSetupFinishRequest>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::verify_totp_setup(state.get_ref(), claims.user_id, body.into_inner(), &ctx).await?,
    )))
}

/// Removes one of the current user's MFA factors after sensitive-action verification.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/auth/mfa/factors/{id}",
    tag = "auth",
    operation_id = "delete_mfa_factor",
    params(("id" = i64, Path, description = "MFA factor ID")),
    request_body = mfa::MfaSensitiveActionRequest,
    responses(
        (status = 200, description = "MFA factor deleted"),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
        (status = 404, description = "MFA factor not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_factor(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    path: web::Path<i64>,
    body: web::Json<mfa::MfaSensitiveActionRequest>,
) -> Result<HttpResponse> {
    let factor_id = *path;
    let ctx = audit::AuditContext::from_request(&req, &claims);
    if !mfa::delete_factor(
        state.get_ref(),
        claims.user_id,
        factor_id,
        body.into_inner(),
        &ctx,
    )
    .await?
    {
        return Err(AsterError::record_not_found(format!(
            "mfa factor #{factor_id}"
        )));
    }
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Regenerates the current user's MFA recovery codes after sensitive-action
/// verification; previous codes are invalidated.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/mfa/recovery-codes/regenerate",
    tag = "auth",
    operation_id = "regenerate_mfa_recovery_codes",
    request_body = mfa::MfaSensitiveActionRequest,
    responses(
        (status = 200, description = "New recovery codes", body = inline(ApiResponse<Vec<String>>)),
        (status = 401, description = crate::api::constants::OPENAPI_UNAUTHORIZED),
    ),
    security(("bearer" = [])),
)]
pub async fn regenerate_recovery_codes(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    body: web::Json<mfa::MfaSensitiveActionRequest>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::regenerate_recovery_codes(state.get_ref(), claims.user_id, body.into_inner(), &ctx)
            .await?,
    )))
}
