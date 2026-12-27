//! 认证 API 路由：`public`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use super::LoginResponse;
use super::{
    AcceptUserInvitationReq, ActionMessageResp, ActivateAccountReq, CheckResp,
    PasswordResetConfirmReq, PasswordResetRequestReq, RegisterReq, RegisterResp,
    ResendRegisterActivationReq, SetupReq, apply_auth_mail_response_floor,
};
use crate::api::api_error_code::ApiErrorCode;
use crate::api::dto::auth::PendingRegistrationResp;
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::config::{
    auth_runtime::{self, RuntimeAuthPolicy},
    cors, site_url,
};
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::auth::local::{
    self, ActivationFailure, RequestClient, SessionDelivery, check_source, wants_bearer_tokens,
};
use crate::services::ops::audit::AuditRequestInfo;
use crate::services::{ops::config, user::account, user::invitation};
use actix_web::{HttpRequest, HttpResponse, http::header, web};
use aster_forge_auth::browser::RequestSourceMode;
use aster_forge_middleware::browser::BrowserHeaders;

fn link_not_valid() -> AsterError {
    AsterError::contact_verification_invalid("the link is not valid any more")
}

fn setup_request_public_origin(req: &HttpRequest) -> Option<String> {
    req.headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .and_then(|origin| cors::normalize_origin(origin, false).ok())
}

async fn promote_secure_share_cookies_for_https_setup(
    state: &PrimaryAppState,
    origin: &str,
    user_id: i64,
) {
    if !origin.starts_with("https://")
        || RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).cookie_secure
    {
        return;
    }

    match config::set(state, auth_runtime::AUTH_COOKIE_SECURE_KEY, "true", user_id).await {
        Ok(_) => tracing::info!(
            origin,
            "enabled secure share verification cookies for HTTPS setup"
        ),
        Err(error) => tracing::warn!(
            origin,
            error = %error,
            "failed to enable secure auth cookies for HTTPS setup"
        ),
    }
}

async fn bootstrap_public_site_url_from_setup(state: &PrimaryAppState, origin: &str, user_id: i64) {
    if !site_url::public_site_urls(state.runtime_config()).is_empty() {
        return;
    }

    match config::set(
        state,
        site_url::PUBLIC_SITE_URL_KEY,
        vec![origin.to_string()],
        user_id,
    )
    .await
    {
        Ok(_) => tracing::info!(origin, "bootstrapped public_site_url from setup request"),
        Err(error) => tracing::warn!(
            origin,
            error = %error,
            "failed to bootstrap public_site_url from setup request"
        ),
    }
}

async fn bootstrap_runtime_config_from_setup(
    state: &PrimaryAppState,
    req: &HttpRequest,
    user_id: i64,
) {
    let Some(origin) = setup_request_public_origin(req) else {
        return;
    };

    promote_secure_share_cookies_for_https_setup(state, &origin, user_id).await;
    bootstrap_public_site_url_from_setup(state, &origin, user_id).await;
}

/// Reports the unauthenticated auth state used by the login/setup screens: setup
/// status, whether users exist, and which login and registration methods are enabled.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/check",
    tag = "auth",
    operation_id = "check_auth_state",
    responses(
        (status = 200, description = "Check result", body = inline(ApiResponse<CheckResp>)),
    ),
)]
pub async fn check(state: web::Data<PrimaryAppState>, req: HttpRequest) -> Result<HttpResponse> {
    let setup = local::check_auth_state(state.get_ref()).await?;
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.get_ref().runtime_config());
    let headers = BrowserHeaders::from_actix(&req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    let csrf_cookie_name = state
        .account_kernel()
        .browser(state.runtime_config())
        .csrf_cookie_name(&headers.request());
    Ok(
        HttpResponse::Ok().json(crate::api::response::success(CheckResp {
            setup_state: setup.state,
            has_users: setup.has_users,
            allow_user_registration: auth_policy.public_registration_enabled(),
            passkey_login_enabled: auth_policy.passkey_login_enabled,
            password_login_enabled: auth_policy.password_login_enabled,
            csrf_cookie_name,
        })),
    )
}

/// One-time initial setup: creates the first admin account. Also bootstraps the
/// public site URL and secure-cookie config from the request origin.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/setup",
    tag = "auth",
    operation_id = "setup",
    request_body = SetupReq,
    responses(
        (status = 201, description = "Admin account created", body = inline(ApiResponse<crate::api::routes::auth::UserInfo>)),
        (status = 400, description = "System already initialized"),
    ),
)]
pub async fn setup(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<SetupReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let response = async {
        let audit_info = AuditRequestInfo::from_request(&req);
        let origin = local::request_origin(&req)?;
        let user = local::setup_with_origin(
            state.get_ref(),
            &body.username,
            &body.email,
            &body.password,
            &origin,
        )
        .await?;
        let audit_ctx = audit_info.to_context(user.id);
        crate::services::ops::audit::log(
            state.get_ref(),
            &audit_ctx,
            crate::services::ops::audit::AuditAction::SystemSetup,
            crate::services::ops::audit::AuditEntityType::User,
            None,
            Some(&user.username),
            None,
        )
        .await;
        bootstrap_runtime_config_from_setup(state.get_ref(), &req, user.id).await;
        let user_info = account::get_self_info(state.get_ref(), user.id).await?;
        Ok(HttpResponse::Created().json(crate::api::response::success(user_info)))
    }
    .await;
    apply_auth_mail_response_floor(started_at).await;
    response
}

/// Registers a new local account and queues the activation email.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/register",
    tag = "auth",
    operation_id = "register",
    request_body = RegisterReq,
    responses(
        (status = 201, description = "Registration successful", body = inline(ApiResponse<RegisterResp>)),
        (status = 400, description = "Validation error"),
    ),
)]
pub async fn register(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<RegisterReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let response = async {
        let audit_info = AuditRequestInfo::from_request(&req);
        let origin = local::request_origin(&req)?;
        let outcome = local::register_with_origin(
            state.get_ref(),
            &body.username,
            &body.email,
            &body.password,
            &origin,
            &audit_info,
        )
        .await?;
        let pending = || {
            crate::api::response::success(RegisterResp::Pending(PendingRegistrationResp {
                email_verified: false,
                requires_activation: true,
            }))
        };
        let body = match outcome {
            local::RegisterOutcome::Created(user) => {
                let audit_ctx = audit_info.to_context(user.id);
                crate::services::ops::audit::log(
                    state.get_ref(),
                    &audit_ctx,
                    crate::services::ops::audit::AuditAction::UserRegister,
                    crate::services::ops::audit::AuditEntityType::User,
                    None,
                    Some(&user.username),
                    None,
                )
                .await;
                if user.email_verified_at.is_some() {
                    let user_info = account::get_self_info(state.get_ref(), user.id).await?;
                    crate::api::response::success(RegisterResp::Account(user_info))
                } else {
                    pending()
                }
            }
            local::RegisterOutcome::AddressTaken => pending(),
        };
        Ok(HttpResponse::Created().json(body))
    }
    .await;
    apply_auth_mail_response_floor(started_at).await;
    response
}

/// Resends the activation email for an unactivated account. The response is
/// intentionally uniform (with a timing floor) and does not reveal whether the
/// account exists or is eligible.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/register/resend",
    tag = "auth",
    operation_id = "resend_register_activation",
    request_body = ResendRegisterActivationReq,
    responses(
        (status = 200, description = "Activation resend request accepted", body = inline(ApiResponse<ActionMessageResp>)),
    ),
)]
pub async fn resend_register_activation(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ResendRegisterActivationReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let audit_info = AuditRequestInfo::from_request(&req);
    let origin = match local::request_origin(&req) {
        Ok(origin) => origin,
        Err(error) => {
            apply_auth_mail_response_floor(started_at).await;
            return Err(error);
        }
    };
    if let Err(error) =
        local::resend_activation(state.get_ref(), &body.identifier, &origin, audit_info)
    {
        apply_auth_mail_response_floor(started_at).await;
        return Err(error);
    }
    apply_auth_mail_response_floor(started_at).await;

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(ActionMessageResp {
            message: "If the account can be reactivated, an activation email will be sent"
                .to_string(),
        })),
    )
}

/// Activates a self-registered account with its mailed link token and password, then signs it in.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/register/activate",
    tag = "auth",
    operation_id = "activate_account",
    request_body = ActivateAccountReq,
    responses(
        (status = 200, description = "Account activated and session issued", body = inline(ApiResponse<crate::api::routes::auth::LoginResponse>)),
        (status = 400, description = "The activation link is not valid any more"),
        (status = 401, description = "Wrong password"),
        (status = 403, description = "Password sign-in is disabled or the request source is untrusted"),
        (status = 429, description = "Sign-in backoff or rate limit"),
    ),
)]
pub async fn activate_account(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ActivateAccountReq>,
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
    match local::confirm_activation_factor(
        state.get_ref(),
        &body.token,
        &body.password,
        &client,
        &audit_info,
    )
    .await?
    {
        Ok(factor) => {
            let outcome = local::sign_in_factor_for_request(
                state.get_ref(),
                &req,
                &factor,
                delivery,
                &audit_info,
            )
            .await?;
            super::session::login_completion_response(state.get_ref(), &req, outcome)
        }
        Err(ActivationFailure::LinkNotValid) => Err(link_not_valid()),
        Err(ActivationFailure::WrongPassword) => {
            Err(AsterError::auth_invalid_credentials("Invalid Credentials"))
        }
        Err(ActivationFailure::Backoff(seconds)) => {
            let seconds = seconds.max(1);
            Err(
                AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
                    .with_retry_after(seconds),
            )
        }
        Err(ActivationFailure::SignInAnotherWay) => Err(auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordLoginDisabled,
            "password login is disabled by administrator policy",
        )),
    }
}

/// Verifies an invitation token and returns its public info (email and target team)
/// so the invitee can preview it before accepting.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/invitations/{token}",
    tag = "auth",
    operation_id = "verify_user_invitation",
    params(("token" = String, Path, description = "Invitation token")),
    responses(
        (status = 200, description = "Invitation is valid", body = inline(ApiResponse<crate::services::user::invitation::PublicUserInvitationInfo>)),
        (status = 400, description = "Invalid invitation"),
    ),
)]
pub async fn verify_user_invitation(
    state: web::Data<PrimaryAppState>,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let info = invitation::verify_public_invitation(state.get_ref(), &path).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(info)))
}

/// Accepts an invitation by creating the user account with the chosen username and
/// password; Forge records the acceptance in the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/invitations/{token}/accept",
    tag = "auth",
    operation_id = "accept_user_invitation",
    params(("token" = String, Path, description = "Invitation token")),
    request_body = AcceptUserInvitationReq,
    responses(
        (status = 201, description = "Invitation accepted", body = inline(ApiResponse<crate::api::routes::auth::UserInfo>)),
        (status = 400, description = "Invalid invitation or validation error"),
    ),
)]
pub async fn accept_user_invitation(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Json<AcceptUserInvitationReq>,
) -> Result<HttpResponse> {
    let audit_info = AuditRequestInfo::from_request(&req);
    let user_id = invitation::accept_invitation(
        state.get_ref(),
        &path,
        &body.username,
        &body.password,
        &audit_info,
    )
    .await?;
    let user_info = account::get_self_info(state.get_ref(), user_id).await?;
    if let Some(group_id) = user_info.policy_group_id {
        state
            .get_ref()
            .policy_snapshot()
            .set_user_policy_group(user_info.id, group_id);
    }
    Ok(HttpResponse::Created().json(crate::api::response::success(user_info)))
}

/// Requests a password reset email. The response is intentionally uniform (with a
/// timing floor) and does not reveal whether the email belongs to an account.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/password/reset/request",
    tag = "auth",
    operation_id = "request_password_reset",
    request_body = PasswordResetRequestReq,
    responses(
        (status = 200, description = "Password reset request accepted", body = inline(ApiResponse<ActionMessageResp>)),
        (status = 400, description = "Invalid email input"),
    ),
)]
pub async fn request_password_reset(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<PasswordResetRequestReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let audit_info = AuditRequestInfo::from_request(&req);
    let origin = match local::request_origin(&req) {
        Ok(origin) => origin,
        Err(error) => {
            apply_auth_mail_response_floor(started_at).await;
            return Err(error);
        }
    };
    if let Err(error) =
        local::request_password_reset_for(state.get_ref(), &body.email, &origin, audit_info)
    {
        apply_auth_mail_response_floor(started_at).await;
        return Err(error);
    }
    apply_auth_mail_response_floor(started_at).await;

    Ok(
        HttpResponse::Ok().json(crate::api::response::success(ActionMessageResp {
            message: "If the account is eligible, a password reset email will be sent".to_string(),
        })),
    )
}

/// Completes a password reset using the emailed token, and records the change in
/// the audit log.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/password/reset/confirm",
    tag = "auth",
    operation_id = "confirm_password_reset",
    request_body = PasswordResetConfirmReq,
    responses(
        (status = 200, description = "Password reset completed or MFA challenge required", body = inline(ApiResponse<LoginResponse>)),
        (status = 400, description = "Invalid token or password"),
        (status = 410, description = "Reset token expired"),
    ),
)]
pub async fn confirm_password_reset(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<PasswordResetConfirmReq>,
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
    let factor = match local::confirm_password_reset_factor(
        state.get_ref(),
        &body.token,
        &body.new_password,
        &audit_info,
    )
    .await?
    {
        Ok(factor) => factor,
        Err(()) => return Err(link_not_valid()),
    };
    let outcome =
        local::sign_in_factor_for_request(state.get_ref(), &req, &factor, delivery, &audit_info)
            .await?;
    super::session::login_completion_response(state.get_ref(), &req, outcome)
}
