//! 认证 API 路由：`mfa`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, Result, auth_mfa_failed_with_code};
use crate::runtime::PrimaryAppState;
use crate::services::auth::local::{
    self, Claims, MfaVerifyOutcome, RequestClient, SessionDelivery, auth_credential, check_source,
    cookie_headers, wants_bearer_tokens, with_cookies,
};
use crate::services::{auth::mfa, ops::audit};
use actix_web::{HttpRequest, HttpResponse, ResponseError as _, web};
use aster_forge_auth::browser::RequestSourceMode;
use mfa::{MfaChallengeVerifyRequest, MfaEmailCodeSendRequest};

fn auth_rate_limited(retry_after_seconds: u64) -> AsterError {
    let seconds = retry_after_seconds.max(1);
    AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
        .with_retry_after(seconds)
}

fn attach_cleared(
    state: &PrimaryAppState,
    req: &HttpRequest,
    cookie: aster_forge_auth::cookies::CookieIntent,
    error: AsterError,
) -> Result<HttpResponse> {
    let mut response = error.error_response();
    for (name, value) in cookie_headers(state, req, &[cookie])? {
        let name = actix_web::http::header::HeaderName::from_lowercase(name.as_bytes())
            .map_err(|_| AsterError::internal_error("invalid cookie header name"))?;
        let value = actix_web::http::header::HeaderValue::from_str(&value)
            .map_err(|_| AsterError::internal_error("invalid cookie header value"))?;
        response.headers_mut().append(name, value);
    }
    Ok(response)
}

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
        (status = 429, description = "Second-factor attempt budget exhausted"),
    ),
)]
pub async fn verify_challenge(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<MfaChallengeVerifyRequest>,
) -> Result<HttpResponse> {
    let checked = check_source(state.get_ref(), &req, RequestSourceMode::OptionalWhenPresent)?;
    let delivery = if wants_bearer_tokens(&req) {
        SessionDelivery::Bearer
    } else {
        SessionDelivery::Browser(checked)
    };
    let method: aster_drive_model::types::MfaMethod = body.method.clone().into();
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    match mfa::verify_pending_challenge(
        state.get_ref(),
        &req,
        method,
        body.code.trim(),
        delivery,
        &audit_info,
    )
    .await?
    {
        MfaVerifyOutcome::SignedIn(session) => {
            let audit_ctx = audit_info.to_context(session.account_id());
            audit::log_with_details(
                state.get_ref(),
                &audit_ctx,
                audit::AuditAction::UserLogin,
                audit::AuditEntityType::AuthSession,
                None,
                Some(session.username()),
                || {
                    audit::details(audit::UserLoginAuditDetails {
                        mfa_required: true,
                        password_change_required: Some(session.password_change_required()),
                        available_methods: None,
                    })
                },
            )
            .await;
            super::session::authenticated_login_response(state.get_ref(), &req, &session)
        }
        MfaVerifyOutcome::Rejected => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaCodeInvalid,
            "invalid MFA code",
        )),
        MfaVerifyOutcome::Limited {
            retry_after_seconds,
        } => Err(auth_rate_limited(retry_after_seconds)),
        MfaVerifyOutcome::SignInAgain { clear } => attach_cleared(
            state.get_ref(),
            &req,
            clear,
            auth_mfa_failed_with_code(ApiErrorCode::AuthMfaFlowInvalid, "MFA challenge is invalid"),
        ),
        MfaVerifyOutcome::Missing => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFlowInvalid,
            "MFA challenge is invalid",
        )),
    }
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
    _body: web::Json<MfaEmailCodeSendRequest>,
) -> Result<HttpResponse> {
    check_source(state.get_ref(), &req, RequestSourceMode::OptionalWhenPresent)?;
    let audit_info = audit::AuditRequestInfo::from_request(&req);
    match mfa::send_pending_email_code(state.get_ref(), &req, &audit_info).await? {
        local::EmailCodeOutcome::Sent {
            expires_in,
            resend_after,
        } => Ok(HttpResponse::Ok().json(crate::api::response::success(
            mfa::MfaEmailCodeSendResponse {
                expires_in,
                resend_after,
            },
        ))),
        local::EmailCodeOutcome::Limited {
            retry_after_seconds,
        } => Err(auth_rate_limited(retry_after_seconds)),
        local::EmailCodeOutcome::NotOffered => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaEmailCodeRequired,
            "email code is not offered for this sign-in",
        )),
        local::EmailCodeOutcome::SignInAgain { clear } => {
            let error = auth_mfa_failed_with_code(
                ApiErrorCode::AuthMfaFlowInvalid,
                "MFA challenge is invalid",
            );
            match clear {
                Some(cookie) => attach_cleared(state.get_ref(), &req, cookie, error),
                None => Err(error),
            }
        }
        local::EmailCodeOutcome::Missing => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFlowInvalid,
            "MFA challenge is invalid",
        )),
    }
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
    req: HttpRequest,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let ctx = audit::AuditContext::from_request(&req, &claims);
    Ok(HttpResponse::Ok().json(crate::api::response::success(
        mfa::start_totp_setup_for_request(state.get_ref(), &req, &ctx).await?,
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
        mfa::verify_totp_setup_for_request(state.get_ref(), &req, body.into_inner(), &ctx).await?,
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
    if !mfa::delete_factor_for_request(
        state.get_ref(),
        &req,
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
        mfa::regenerate_recovery_codes_for_request(
            state.get_ref(),
            &req,
            body.into_inner(),
            &ctx,
        )
        .await?,
    )))
}
