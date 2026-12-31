//! "Confirm it's you" routes: an operation that needs a recent sign-in answers
//! `403 auth.recent_sign_in_required`; the signed-in user confirms with the account's password,
//! a TOTP code or a passkey here, and the client repeats the operation. The session goes on as
//! it is: no cookie is set and no session ends.

use super::{PasskeyLoginFinishReq, ReverifyReq};
#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::auth::local::{self, PasswordReverification, ReverifyCredential};
use crate::services::auth::passkey;
use actix_web::{HttpRequest, HttpResponse, web};

/// Confirms the signed-in user with the account's password, a TOTP code, and lets the
/// session count as just signed in.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/reverify",
    tag = "auth",
    operation_id = "reverify",
    request_body = ReverifyReq,
    responses(
        (status = 200, description = "Confirmed: the session counts as just signed in; repeat the operation"),
        (status = 400, description = "Neither password nor code supplied, or both"),
        (status = 401, description = "Wrong password or code (`auth.credentials_failed`), TOTP code required (`auth.mfa_factor_required`), or the session has ended (`auth.sign_in_again`)"),
        (status = 403, description = "CSRF token missing or invalid, or untrusted request source"),
        (status = 429, description = "Login backoff, second-factor attempt budget, or auth rate limit"),
    ),
    security(("bearer" = [])),
)]
pub async fn reverify(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ReverifyReq>,
) -> Result<HttpResponse> {
    let body = body.into_inner();
    let password = body.password.as_deref().filter(|value| !value.is_empty());
    let code = body
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let credential = match (password, code) {
        (Some(password), None) => ReverifyCredential::Password(password),
        (None, Some(code)) => ReverifyCredential::Totp(code),
        _ => {
            return Err(AsterError::validation_error(
                "provide either password or code",
            ));
        }
    };
    match local::reverify_for_request(state.get_ref(), &req, credential).await? {
        PasswordReverification::Confirmed => {
            Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
        }
        PasswordReverification::Backoff {
            retry_after_seconds,
        } => {
            let seconds = retry_after_seconds.max(1);
            tracing::warn!(
                retry_after_seconds,
                "reverify rejected by login failure backoff"
            );
            Err(
                AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
                    .with_retry_after(seconds),
            )
        }
    }
}

/// Begins a confirmation with a passkey: a `WebAuthn` assertion challenge.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/reverify/passkey/start",
    tag = "auth",
    operation_id = "start_passkey_reverify",
    responses(
        (status = 200, description = "Passkey reverify challenge", body = inline(ApiResponse<passkey::PasskeyLoginStartResp>)),
        (status = 401, description = "Not authenticated"),
        (status = 403, description = "CSRF token missing or invalid, passkey sign-in is off, restricted session, or untrusted request source"),
        (status = 429, description = "Per-IP auth rate limit"),
    ),
    security(("bearer" = [])),
)]
pub async fn start_passkey_reverify(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
) -> Result<HttpResponse> {
    let resp = passkey::start_reverify(state.get_ref(), &req).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
}

/// Confirms the signed-in user with one of the account's passkeys.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/reverify/passkey/finish",
    tag = "auth",
    operation_id = "finish_passkey_reverify",
    request_body = PasskeyLoginFinishReq,
    responses(
        (status = 200, description = "Confirmed: the session counts as just signed in; repeat the operation"),
        (status = 401, description = "The assertion does not verify or the passkey is another account's (`auth.credentials_failed`), or the session has ended (`auth.sign_in_again`)"),
        (status = 403, description = "CSRF token missing or invalid, passkey sign-in is off, restricted session, or untrusted request source"),
        (status = 429, description = "Per-IP auth rate limit"),
    ),
    security(("bearer" = [])),
)]
pub async fn finish_passkey_reverify(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<PasskeyLoginFinishReq>,
) -> Result<HttpResponse> {
    let body = body.into_inner();
    passkey::finish_reverify(
        state.get_ref(),
        &req,
        &body.flow_id,
        body.credential.clone(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}
