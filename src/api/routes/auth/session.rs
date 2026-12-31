//! 认证 API 路由：`session`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use std::collections::HashSet;

use super::{
    AuthTokenResp, ChangePasswordReq, LoginResponse, MeQuery, apply_auth_mail_response_floor,
    storage_event_frame,
};
use crate::api::response::RemovedCountResponse;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, StorageChangeRuntimeState};
use crate::services::auth::local::{
    self, Claims, PanelRefresh, PanelSession, RequestClient, SessionDelivery, auth_credential,
    check_source, cookie_headers, wants_bearer_tokens, with_cookies,
};
use crate::services::events::storage_change::StorageChangeWorkspace;
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use crate::services::{user::account, workspace::team};
use actix_web::{HttpRequest, HttpResponse, ResponseError as _, web};
use aster_forge_auth::browser::RequestSourceMode;
use aster_forge_auth::sessions::RefreshRefusal;
use aster_forge_auth::tokens::Restriction;
use bytes::Bytes;
use tokio_util::sync::CancellationToken;

fn bearer_tokens(session: &PanelSession) -> (Option<String>, Option<String>) {
    (
        session.access_token().map(str::to_owned),
        session.refresh_token().map(str::to_owned),
    )
}

fn login_response_body(session: &PanelSession) -> LoginResponse {
    let (access_token, refresh_token) = bearer_tokens(session);
    let expires_in = session.expires_in();
    match session.auth_token_status() {
        local::AuthTokenStatus::Authenticated => LoginResponse::Authenticated {
            expires_in,
            access_token,
            refresh_token,
        },
        local::AuthTokenStatus::PasswordChangeRequired => LoginResponse::PasswordChangeRequired {
            expires_in,
            access_token,
            refresh_token,
        },
        local::AuthTokenStatus::AccessReviewRequired => LoginResponse::AccessReviewRequired {
            expires_in,
            access_token,
            refresh_token,
        },
    }
}

pub(super) fn authenticated_login_response(
    state: &PrimaryAppState,
    req: &HttpRequest,
    session: &PanelSession,
) -> Result<HttpResponse> {
    if session.restriction() == Restriction::ReviewAccess {
        tracing::info!(
            user_id = session.account_id(),
            "password reset session requires access review"
        );
    }
    Ok(
        with_cookies(state, req, HttpResponse::Ok(), session.cookies())?
            .json(crate::api::response::success(login_response_body(session))),
    )
}

pub(super) fn login_completion_response(
    state: &PrimaryAppState,
    req: &HttpRequest,
    completion: local::PasswordLoginOutcome,
) -> Result<HttpResponse> {
    match completion {
        local::PasswordLoginOutcome::SignedIn(session) => {
            authenticated_login_response(state, req, &session)
        }
        local::PasswordLoginOutcome::MfaRequired(pending) => {
            Ok(
                with_cookies(state, req, HttpResponse::Ok(), &[pending.cookie])?.json(
                    crate::api::response::success(LoginResponse::MfaRequired {
                        flow_token: pending.flow_token,
                        expires_in: pending.expires_in,
                        methods: pending.methods,
                    }),
                ),
            )
        }
        local::PasswordLoginOutcome::Backoff {
            retry_after_seconds,
        } => {
            let seconds = retry_after_seconds.max(1);
            Err(
                AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
                    .with_retry_after(seconds),
            )
        }
    }
}

fn auth_token_body(session: &PanelSession) -> AuthTokenResp {
    let (access_token, refresh_token) = bearer_tokens(session);
    AuthTokenResp {
        expires_in: session.expires_in(),
        status: session.auth_token_status(),
        access_token,
        refresh_token,
    }
}

fn attach_cleared_cookies(
    state: &PrimaryAppState,
    req: &HttpRequest,
    cookies: &[aster_forge_auth::cookies::CookieIntent],
    error: AsterError,
) -> Result<HttpResponse> {
    let mut response = error.error_response();
    for (name, value) in cookie_headers(state, req, cookies)? {
        let name = actix_web::http::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AsterError::internal_error("invalid cookie header name"))?;
        let value = actix_web::http::header::HeaderValue::from_str(&value)
            .map_err(|_| AsterError::internal_error("invalid cookie header value"))?;
        response.headers_mut().append(name, value);
    }
    Ok(response)
}

/// Rechecks the writer before a heartbeat or event can leave an established SSE connection.
/// A late presentation-cache fill must never restore a revoked, disabled or restricted account.
/// Team visibility is refreshed only when requested by the event/heartbeat path.
///
/// # Errors
/// Returns the live account rejection or database failure; callers close the stream on either
/// result and must not emit the pending event after revalidation fails.
async fn revalidate_storage_event_stream(
    state: &PrimaryAppState,
    user_id: i64,
    session_version: i64,
    refresh_visible_teams: bool,
) -> Result<Option<HashSet<i64>>> {
    let snapshot = local::get_current_auth_snapshot(state, user_id).await?;
    if !snapshot.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if snapshot.session_version != session_version {
        return Err(AsterError::auth_token_invalid("session revoked"));
    }
    if local::password_change_required_for_snapshot(state, snapshot) {
        return Err(AsterError::auth_token_invalid("password change required"));
    }
    if !refresh_visible_teams {
        return Ok(None);
    }

    team::list_user_team_ids(state, user_id, false)
        .await
        .map(Some)
}

async fn wait_for_shutdown_signal(shutdown_token: Option<CancellationToken>) {
    match shutdown_token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// SSE endpoint streaming storage change events for the current user. Emits 15s
/// heartbeats, revalidates the account and team visibility before each delivery,
/// and closes the stream on credential expiry or revocation.
pub async fn get_storage_events(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
    shutdown_token: Option<web::Data<CancellationToken>>,
) -> Result<HttpResponse> {
    let user_id = claims.user_id;
    let session_version = claims.session_version;
    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .map_err(|error| AsterError::internal_error(error.to_string()))?
        .timestamp();
    let now = usize::try_from(now)
        .map_err(|_| AsterError::auth_token_invalid("invalid credential expiry"))?;
    let remaining = claims
        .exp
        .checked_sub(now)
        .filter(|seconds| *seconds > 0)
        .ok_or_else(|| AsterError::auth_token_invalid("access token expired"))?;
    let expires_in = std::time::Duration::from_secs(
        u64::try_from(remaining)
            .map_err(|_| AsterError::auth_token_invalid("access token expired"))?,
    );
    let expires_at = tokio::time::Instant::now()
        .checked_add(expires_in)
        .ok_or_else(|| AsterError::auth_token_invalid("invalid credential expiry"))?;
    let shutdown_token = shutdown_token.map(|token| token.get_ref().clone());
    if shutdown_token
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        tracing::debug!(
            user_id,
            "rejecting storage change event stream during server shutdown"
        );
        return Ok(HttpResponse::NoContent()
            .insert_header(("Cache-Control", "no-cache"))
            .finish());
    }

    let visible_team_ids =
        revalidate_storage_event_stream(state.get_ref(), user_id, session_version, true)
            .await?
            .ok_or_else(|| {
                AsterError::internal_error("visible teams missing after SSE auth check")
            })?;
    let permit = state.storage_event_streams.admit(user_id)?;
    let mut rx = state.get_ref().storage_change_bus().subscribe();

    let stream = async_stream::stream! {
        let _permit = permit;
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut visible_team_ids = visible_team_ids;

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown_signal(shutdown_token.clone()) => {
                    tracing::info!(
                        user_id,
                        "closing storage change event stream during server shutdown"
                    );
                    break;
                }
                _ = tokio::time::sleep_until(expires_at) => {
                    tracing::debug!(user_id, "closing storage change event stream after credential expiry");
                    break;
                }
                _ = heartbeat.tick() => {
                    match revalidate_storage_event_stream(state.get_ref(), user_id, session_version, true).await {
                        Ok(Some(updated_team_ids)) => {
                            visible_team_ids = updated_team_ids;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::info!(
                                user_id,
                                error_code = error.code(),
                                error = error.message(),
                                "closing storage change event stream after periodic auth revalidation failed"
                            );
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= expires_at { break; }
                    yield Ok::<Bytes, actix_web::Error>(Bytes::from_static(b": keep-alive\n\n"));
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(event) => {
                            // Unrelated personal events need no database read.
                            // Team membership must still be refreshed before
                            // delivery; a cached team set is not authority.
                            if matches!(event.audience,
                                crate::services::events::storage_change::StorageChangeAudience::User(target)
                                if target != user_id)
                            {
                                continue;
                            }
                            let refresh_visible_teams =
                                matches!(event.workspace, Some(StorageChangeWorkspace::Team { .. }));
                            match revalidate_storage_event_stream(
                                state.get_ref(),
                                user_id,
                                session_version,
                                refresh_visible_teams,
                            )
                            .await
                            {
                                Ok(Some(updated_team_ids)) => {
                                    visible_team_ids = updated_team_ids;
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    tracing::info!(
                                        user_id,
                                        error_code = error.code(),
                                        error = error.message(),
                                        "closing storage change event stream after event auth revalidation failed"
                                    );
                                    break;
                                }
                            }
                            if tokio::time::Instant::now() >= expires_at { break; }
                            if !event.is_visible_to(user_id, &visible_team_ids) {
                                continue;
                            }
                            if let Some(frame) = storage_event_frame(&event) {
                                yield Ok(frame);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(user_id, skipped, "storage change event stream lagged");
                            if let Err(error) =
                                revalidate_storage_event_stream(state.get_ref(), user_id, session_version, false).await
                            {
                                tracing::info!(
                                    user_id,
                                    error_code = error.code(),
                                    error = error.message(),
                                    "closing storage change event stream after lagged auth revalidation failed"
                                );
                                break;
                            }
                            if tokio::time::Instant::now() >= expires_at { break; }
                            if let Some(frame) = storage_event_frame(
                                &crate::services::events::storage_change::StorageChangeEvent::sync_required(),
                            ) {
                                yield Ok(frame);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };

    Ok(HttpResponse::Ok()
        .content_type("text/event-stream")
        .insert_header(("Cache-Control", "no-cache"))
        .insert_header(("Connection", "keep-alive"))
        .insert_header(("Content-Encoding", "identity"))
        .insert_header(("X-Accel-Buffering", "no"))
        .streaming(stream))
}
/// Finishes the access review a password reset opened: every other session of the account ends
/// and this session goes on with fresh credentials.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/access-review/finish",
    tag = "auth",
    operation_id = "finish_access_review",
    responses(
        (status = 200, description = "Access review finished and session renewed", body = inline(ApiResponse<AuthTokenResp>)),
        (status = 401, description = "Session ended; sign in again"),
        (status = 403, description = "Restricted session or untrusted request source"),
        (status = 409, description = "No access review is due"),
    ),
    security(("bearer" = [])),
)]
pub async fn finish_access_review(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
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
    let session =
        local::finish_access_review_for_request(state.get_ref(), &req, delivery, &audit_info)
            .await?;
    Ok(
        with_cookies(state.get_ref(), &req, HttpResponse::Ok(), session.cookies())?
            .json(crate::api::response::success(auth_token_body(&session))),
    )
}

/// Logs in with identifier (username or email) and password; on success sets the
/// session tokens in HttpOnly cookies, or returns an MFA challenge when required.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/login",
    tag = "auth",
    operation_id = "login",
    request_body = super::LoginReq,
    responses(
        (status = 200, description = "Login completed or MFA challenge required", body = inline(ApiResponse<LoginResponse>)),
        (status = 401, description = "Invalid credentials"),
        (status = 403, description = "Password login is disabled by administrator policy"),
        (status = 429, description = "Login backoff or rate limit"),
    ),
)]
pub async fn login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<super::LoginReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let response = async {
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
        let client = RequestClient::of(&req)?;
        let audit_info = AuditRequestInfo::from_request(&req);
        let outcome = local::sign_in_with_password(
            state.get_ref(),
            &body.identifier,
            &body.password,
            delivery,
            &client,
            &audit_info,
        )
        .await?;
        let response = login_completion_response(state.get_ref(), &req, outcome)?;
        if response.status() == actix_web::http::StatusCode::OK {
            audit::log_with_details(
                state.get_ref(),
                &audit_info.to_context(0),
                audit::AuditAction::UserLogin,
                audit::AuditEntityType::AuthSession,
                None,
                Some(body.identifier.as_str()),
                || {
                    audit::details(audit::UserLoginAuditDetails {
                        mfa_required: false,
                        password_change_required: None,
                        available_methods: None,
                    })
                },
            )
            .await;
        }
        Ok(response)
    }
    .await;
    apply_auth_mail_response_floor(started_at).await;
    response
}

/// Rotates the refresh token through Forge's browser session transport.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/refresh",
    tag = "auth",
    operation_id = "refresh",
    responses(
        (status = 200, description = "Tokens refreshed, new access/refresh tokens set in HttpOnly cookies", body = inline(ApiResponse<AuthTokenResp>)),
        (status = 401, description = "Invalid refresh token"),
        (status = 403, description = "CSRF token missing or invalid, or untrusted request source"),
    ),
)]
pub async fn refresh(state: web::Data<PrimaryAppState>, req: HttpRequest) -> Result<HttpResponse> {
    match local::refresh_browser(state.get_ref(), &req).await? {
        PanelRefresh::Rotated(session) => {
            Ok(
                with_cookies(state.get_ref(), &req, HttpResponse::Ok(), session.cookies())?
                    .json(crate::api::response::success(auth_token_body(&session))),
            )
        }
        PanelRefresh::Refused { cleared, reason } => {
            let error = match reason {
                RefreshRefusal::Invalid => AsterError::auth_token_invalid("invalid refresh token"),
                RefreshRefusal::Ended => AsterError::auth_token_invalid("session ended"),
                RefreshRefusal::Reused => {
                    AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected")
                }
            };
            attach_cleared_cookies(state.get_ref(), &req, &cleared, error)
        }
    }
}

/// Logs out the current session through Forge's browser transport and clears the auth cookies.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/logout",
    tag = "auth",
    operation_id = "logout",
    responses(
        (status = 200, description = "Logged out, cookies cleared"),
        (status = 403, description = "CSRF token missing or invalid, or untrusted request source"),
    ),
)]
pub async fn logout(state: web::Data<PrimaryAppState>, req: HttpRequest) -> Result<HttpResponse> {
    let signed_out = local::sign_out_browser(state.get_ref(), &req).await?;
    Ok(with_cookies(
        state.get_ref(),
        &req,
        HttpResponse::Ok(),
        &signed_out.cookies,
    )?
    .json(crate::api::response::empty_success()))
}

/// Returns the current user's profile, settings, quota, and team memberships;
/// supports field selection for lighter responses.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/me",
    tag = "auth",
    operation_id = "me",
    params(MeQuery),
    responses(
        (status = 200, description = "Current user info", body = inline(ApiResponse<crate::api::routes::auth::MeResponse>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn me(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    query: web::Query<MeQuery>,
) -> Result<HttpResponse> {
    let access_token_expires_at = i64::try_from(claims.exp).unwrap_or(i64::MAX);
    let live = local::current_live(state.get_ref(), &req).await?;
    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
        .map_err(|error| AsterError::internal_error(error.to_string()))?;
    let session = account::MeSessionHint {
        status: local::AuthTokenStatus::of(live.restriction()),
        recent_until: live.recent_until(),
        now,
    };
    match query.selected_fields()? {
        Some(fields) => {
            let resp = account::get_me_partial(
                state.get_ref(),
                claims.user_id,
                access_token_expires_at,
                fields,
                session,
            )
            .await?;
            Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
        }
        None => {
            let resp = account::get_me(
                state.get_ref(),
                claims.user_id,
                access_token_expires_at,
                session,
            )
            .await?;
            Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
        }
    }
}

/// Lists the current user's active login devices, marking the caller's own session.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/sessions",
    tag = "auth",
    operation_id = "list_auth_sessions",
    responses(
        (status = 200, description = "Active login devices", body = inline(ApiResponse<Vec<crate::services::auth::local::AuthSessionInfo>>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_sessions(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let sessions =
        local::list_auth_sessions(state.get_ref(), claims.user_id, Some(claims.sid.as_str()))
            .await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(sessions)))
}

/// Revokes all of the current user's sessions except the caller's own, and records
/// the action in the audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/auth/sessions/others",
    tag = "auth",
    operation_id = "revoke_other_auth_sessions",
    responses(
        (status = 200, description = "Other login devices revoked", body = inline(ApiResponse<crate::api::response::RemovedCountResponse>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_other_sessions(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let removed = local::revoke_other_sessions_for_request(state.get_ref(), &req).await?;
    let ctx = AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserRevokeOtherSessions,
        crate::services::ops::audit::AuditEntityType::AuthSession,
        None,
        None,
        || {
            audit::details(audit::AuthSessionAuditDetails {
                session_id: None,
                removed: Some(removed),
                revoked_current: false,
            })
        },
    )
    .await;
    Ok(
        HttpResponse::Ok().json(crate::api::response::success(RemovedCountResponse {
            removed,
        })),
    )
}

/// Revokes one of the current user's sessions by ID; clearing the caller's own
/// cookies when it revokes the current session.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/auth/sessions/{id}",
    tag = "auth",
    operation_id = "revoke_auth_session",
    params(("id" = String, Path, description = "Session ID")),
    responses(
        (status = 200, description = "Login device revoked"),
        (status = 401, description = "Not authenticated"),
        (status = 404, description = "Session not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_session(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    path: web::Path<String>,
) -> Result<HttpResponse> {
    let session_id = path.into_inner();
    let revoked_current =
        local::revoke_session_for_request(state.get_ref(), &req, session_id.as_str()).await?;
    let ctx = AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserRevokeSession,
        crate::services::ops::audit::AuditEntityType::AuthSession,
        None,
        Some(session_id.as_str()),
        || {
            audit::details(audit::AuthSessionAuditDetails {
                session_id: Some(session_id.as_str()),
                removed: None,
                revoked_current,
            })
        },
    )
    .await;

    let cleared = if revoked_current {
        local::context::browser(state.get_ref()).cleared()
    } else {
        Vec::new()
    };
    Ok(
        with_cookies(state.get_ref(), &req, HttpResponse::Ok(), &cleared)?
            .json(crate::api::response::empty_success()),
    )
}

/// Changes the current user's password after verifying the current one; issues new
/// session tokens and records the change in the audit log.
#[aster_forge_api_docs_macros::path(
    put,
    path = "/api/v1/auth/password",
    tag = "auth",
    operation_id = "change_password",
    request_body = ChangePasswordReq,
    responses(
        (status = 200, description = "Password updated", body = inline(ApiResponse<AuthTokenResp>)),
        (status = 400, description = "Invalid new password"),
        (status = 401, description = "Current password is invalid"),
    ),
    security(("bearer" = [])),
)]
pub async fn put_password(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    claims: web::ReqData<Claims>,
    body: web::Json<ChangePasswordReq>,
) -> Result<HttpResponse> {
    let _ = claims;
    let checked = check_source(
        state.get_ref(),
        &req,
        RequestSourceMode::OptionalWhenPresent,
    )?;
    let delivery = match auth_credential(&req) {
        local::AuthCredential::Bearer => SessionDelivery::Bearer,
        local::AuthCredential::Cookie => SessionDelivery::Browser(checked),
    };
    let audit_info = AuditRequestInfo::from_request(&req);
    let session = local::change_password_for_request(
        state.get_ref(),
        &req,
        body.current_password.as_deref(),
        &body.new_password,
        body.code.as_deref(),
        delivery,
        &audit_info,
    )
    .await?;
    Ok(
        with_cookies(state.get_ref(), &req, HttpResponse::Ok(), session.cookies())?
            .json(crate::api::response::success(auth_token_body(&session))),
    )
}
