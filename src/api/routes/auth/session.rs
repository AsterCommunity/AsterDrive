//! 认证 API 路由：`session`。

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use std::collections::HashSet;

use super::{
    AuthTokenResp, ChangePasswordReq, LoginResponse, MeQuery, apply_auth_mail_response_floor,
    storage_event_frame,
};
use crate::api::request_auth::{access_cookie_token, bearer_token};
use crate::api::response::RemovedCountResponse;
use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::config::site_url;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, StorageChangeRuntimeState};
use crate::services::auth::local::Claims;
use crate::services::auth::mfa::PrimaryLoginCompletion;
use crate::services::events::storage_change::StorageChangeWorkspace;
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use crate::services::{auth::local, user::account, workspace::team};
use actix_web::{HttpRequest, HttpResponse, web};
use aster_drive_model::types::TokenType;
use aster_forge_middleware::actix::csrf::{self, RequestSourceMode};
use aster_forge_utils::numbers::{u64_to_i64, usize_to_i64};
use bytes::Bytes;
use tokio_util::sync::CancellationToken;

use super::cookies::{
    REFRESH_COOKIE, build_access_cookie, build_csrf_cookie, build_refresh_cookie,
    clear_access_cookie, clear_csrf_cookie, clear_refresh_cookie,
};

/// The refresh session of the request's refresh cookie: `None` when the cookie is missing or
/// holds no valid refresh token. Resolving the token reads the account, so a database failure is
/// an error, never "no current session".
async fn refresh_cookie_jti(state: &PrimaryAppState, req: &HttpRequest) -> Result<Option<String>> {
    let Some(cookie) = req.cookie_0_18(REFRESH_COOKIE) else {
        return Ok(None);
    };
    let claims = match local::verify_token(
        state.writer_db(),
        cookie.value(),
        state.config().auth.jwt_secret.as_str(),
        &state.forge_stores.time_source,
    )
    .await
    {
        Ok(claims) => claims,
        Err(AsterError::AuthTokenInvalid(_) | AsterError::AuthTokenExpired(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((claims.token_type == TokenType::Refresh)
        .then_some(claims.jti)
        .flatten())
}

pub(super) fn authenticated_login_response(
    state: &PrimaryAppState,
    access_token: &str,
    refresh_token: &str,
    password_change_required: bool,
) -> Result<HttpResponse> {
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    let secure = auth_policy.cookie_secure;
    let csrf_token = csrf::build_csrf_token();
    let access_ttl = u64_to_i64(auth_policy.access_token_ttl_secs, "access token ttl")?;
    let refresh_ttl = u64_to_i64(auth_policy.refresh_token_ttl_secs, "refresh token ttl")?;
    Ok(HttpResponse::Ok()
        .cookie_0_18(build_access_cookie(access_token, access_ttl, secure))
        .cookie_0_18(build_refresh_cookie(refresh_token, refresh_ttl, secure))
        .cookie_0_18(build_csrf_cookie(&csrf_token, refresh_ttl, secure))
        .json(crate::api::response::success(if password_change_required {
            LoginResponse::PasswordChangeRequired {
                expires_in: auth_policy.access_token_ttl_secs,
            }
        } else {
            LoginResponse::Authenticated {
                expires_in: auth_policy.access_token_ttl_secs,
            }
        })))
}

pub(super) fn login_completion_response(
    state: &PrimaryAppState,
    result: PrimaryLoginCompletion,
) -> Result<HttpResponse> {
    match result {
        PrimaryLoginCompletion::Authenticated(result) => authenticated_login_response(
            state,
            &result.access_token,
            &result.refresh_token,
            result.password_change_required,
        ),
        PrimaryLoginCompletion::MfaRequired(challenge) => {
            let mut response = HttpResponse::Ok();
            if let Some(binding) = challenge.browser_binding {
                response.cookie_0_18(super::cookies::build_mfa_binding_cookie(
                    &challenge.flow_token,
                    &binding.secret,
                    RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).cookie_secure,
                ));
            }
            Ok(
                response.json(crate::api::response::success(LoginResponse::MfaRequired {
                    flow_token: challenge.flow_token,
                    expires_in: challenge.expires_in,
                    methods: challenge.methods,
                })),
            )
        }
    }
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
    let expires_at = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(
            u64::try_from(claims.exp)
                .map_err(|_| AsterError::auth_token_invalid("invalid credential expiry"))?,
        ))
        .ok_or_else(|| AsterError::auth_token_invalid("invalid credential expiry"))?;
    let expires_in = expires_at
        .duration_since(std::time::SystemTime::now())
        .map_err(|_| AsterError::auth_token_invalid("access token expired"))?;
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
    ),
)]
pub async fn login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<super::LoginReq>,
) -> Result<HttpResponse> {
    let started_at = tokio::time::Instant::now();
    let response = async {
        csrf::ensure_request_source_allowed(
            &req,
            &site_url::public_site_urls(state.get_ref().runtime_config()),
            RequestSourceMode::OptionalWhenPresent,
        )?;
        let audit_info = AuditRequestInfo::from_request(&req);
        let result = local::login_with_audit(
            state.get_ref(),
            &body.identifier,
            &body.password,
            &audit_info,
        )
        .await?;
        login_completion_response(state.get_ref(), result)
    }
    .await;
    apply_auth_mail_response_floor(started_at).await;
    response
}

/// Rotates the refresh token and issues new session tokens in HttpOnly cookies,
/// guarded by CSRF double-submit.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/refresh",
    tag = "auth",
    operation_id = "refresh",
    responses(
        (status = 200, description = "Tokens refreshed, new access/refresh tokens set in HttpOnly cookies", body = inline(ApiResponse<AuthTokenResp>)),
        (status = 401, description = "Invalid refresh token"),
    ),
)]
pub async fn refresh(state: web::Data<PrimaryAppState>, req: HttpRequest) -> Result<HttpResponse> {
    csrf::ensure_request_source_allowed(
        &req,
        &site_url::public_site_urls(state.get_ref().runtime_config()),
        RequestSourceMode::OptionalWhenPresent,
    )?;
    csrf::ensure_double_submit_token(&req)?;
    let audit_info = AuditRequestInfo::from_request(&req);
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.get_ref().runtime_config());
    let refresh_tok = req
        .cookie_0_18(REFRESH_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| AsterError::auth_token_invalid("missing refresh cookie"))?;

    let (access, refresh_token) = local::refresh_tokens(
        state.get_ref(),
        &refresh_tok,
        audit_info.ip_address.as_deref(),
        audit_info.user_agent.as_deref(),
    )
    .await?;

    let secure = auth_policy.cookie_secure;
    let csrf_token = csrf::build_csrf_token();
    let access_ttl = u64_to_i64(auth_policy.access_token_ttl_secs, "access token ttl")?;
    let refresh_ttl = u64_to_i64(auth_policy.refresh_token_ttl_secs, "refresh token ttl")?;
    Ok(HttpResponse::Ok()
        .cookie_0_18(build_access_cookie(&access, access_ttl, secure))
        .cookie_0_18(build_refresh_cookie(&refresh_token, refresh_ttl, secure))
        .cookie_0_18(build_csrf_cookie(&csrf_token, refresh_ttl, secure))
        .json(crate::api::response::success(AuthTokenResp {
            expires_in: auth_policy.access_token_ttl_secs,
        })))
}

/// Logs out the current session: durably revokes the refresh token (failing closed
/// on writer errors) and clears the auth cookies.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/logout",
    tag = "auth",
    operation_id = "logout",
    responses(
        (status = 200, description = "Logged out, cookies cleared"),
    ),
)]
pub async fn logout(state: web::Data<PrimaryAppState>, req: HttpRequest) -> HttpResponse {
    if access_cookie_token(&req).is_some() || req.cookie_0_18(REFRESH_COOKIE).is_some() {
        if let Err(error) = csrf::ensure_request_source_allowed(
            &req,
            &site_url::public_site_urls(state.get_ref().runtime_config()),
            RequestSourceMode::OptionalWhenPresent,
        ) {
            return actix_web::ResponseError::error_response(&AsterError::from(error));
        }
        if let Err(error) = csrf::ensure_double_submit_token(&req) {
            return actix_web::ResponseError::error_response(&AsterError::from(error));
        }
    }

    let audit_info = AuditRequestInfo::from_request(&req);
    if let Some(refresh_token) = req
        .cookie_0_18(REFRESH_COOKIE)
        .map(|cookie| cookie.value().to_string())
        && let Err(error) = local::revoke_refresh_token(state.get_ref(), &refresh_token).await
    {
        tracing::warn!("failed to revoke refresh token on logout: {error}");
        // A successful logout must have a durable revocation. Clearing only the browser's
        // cookies on a writer failure would leave a racing refresh response usable.
        return actix_web::ResponseError::error_response(&error);
    }
    for token in [
        req.cookie_0_18(REFRESH_COOKIE)
            .map(|cookie| cookie.value().to_string()),
        access_cookie_token(&req),
        bearer_token(&req),
    ]
    .into_iter()
    .flatten()
    {
        if local::log_logout_for_token(state.get_ref(), &token, &audit_info).await {
            break;
        }
    }

    let secure =
        RuntimeAuthPolicy::from_runtime_config(state.get_ref().runtime_config()).cookie_secure;
    HttpResponse::Ok()
        .cookie_0_18(clear_access_cookie(secure))
        .cookie_0_18(clear_refresh_cookie(secure))
        .cookie_0_18(clear_csrf_cookie(secure))
        .json(crate::api::response::empty_success())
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
    claims: web::ReqData<Claims>,
    query: web::Query<MeQuery>,
) -> Result<HttpResponse> {
    let access_token_expires_at = usize_to_i64(claims.exp, "jwt exp")?;
    match query.selected_fields()? {
        Some(fields) => {
            let resp = account::get_me_partial(
                state.get_ref(),
                claims.user_id,
                access_token_expires_at,
                fields,
            )
            .await?;
            Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
        }
        None => {
            let resp =
                account::get_me(state.get_ref(), claims.user_id, access_token_expires_at).await?;
            Ok(HttpResponse::Ok().json(crate::api::response::success(resp)))
        }
    }
}

/// Lists the current user's active login devices, marking the one matching the
/// caller's refresh session.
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
    req: HttpRequest,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let sessions = local::list_auth_sessions(
        state.get_ref(),
        claims.user_id,
        refresh_cookie_jti(state.get_ref(), &req).await?.as_deref(),
    )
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
    let current_refresh_jti = refresh_cookie_jti(state.get_ref(), &req)
        .await?
        .ok_or_else(|| AsterError::auth_token_invalid("missing current refresh session"))?;
    let removed =
        local::revoke_other_auth_sessions(state.get_ref(), claims.user_id, &current_refresh_jti)
            .await?;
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
    let current_refresh_jti = refresh_cookie_jti(state.get_ref(), &req).await?;
    let revoked_current = local::revoke_auth_session(
        state.get_ref(),
        claims.user_id,
        path.as_str(),
        current_refresh_jti.as_deref(),
    )
    .await?;
    let ctx = AuditContext::from_request(&req, &claims);
    audit::log_with_details(
        state.get_ref(),
        &ctx,
        audit::AuditAction::UserRevokeSession,
        crate::services::ops::audit::AuditEntityType::AuthSession,
        None,
        Some(path.as_str()),
        || {
            audit::details(audit::AuthSessionAuditDetails {
                session_id: Some(path.as_str()),
                removed: None,
                revoked_current,
            })
        },
    )
    .await;

    let secure =
        RuntimeAuthPolicy::from_runtime_config(state.get_ref().runtime_config()).cookie_secure;
    let mut response = HttpResponse::Ok();
    if revoked_current {
        response
            .cookie_0_18(clear_access_cookie(secure))
            .cookie_0_18(clear_refresh_cookie(secure))
            .cookie_0_18(clear_csrf_cookie(secure));
    }
    Ok(response.json(crate::api::response::empty_success()))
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
    let ctx = AuditContext::from_request(&req, &claims);
    let user = local::change_password_with_audit(
        state.get_ref(),
        &claims,
        &body.current_password,
        &body.new_password,
        &ctx,
    )
    .await?;
    let auth_policy = RuntimeAuthPolicy::from_runtime_config(state.get_ref().runtime_config());
    let (access_token, refresh_token) = local::issue_tokens_for_session(
        state.get_ref(),
        user.id,
        &claims.sub,
        user.session_version,
        ctx.ip_address.as_deref(),
        ctx.user_agent.as_deref(),
    )
    .await?;

    let secure = auth_policy.cookie_secure;
    let csrf_token = csrf::build_csrf_token();
    let access_ttl = u64_to_i64(auth_policy.access_token_ttl_secs, "access token ttl")?;
    let refresh_ttl = u64_to_i64(auth_policy.refresh_token_ttl_secs, "refresh token ttl")?;
    Ok(HttpResponse::Ok()
        .cookie_0_18(build_access_cookie(&access_token, access_ttl, secure))
        .cookie_0_18(build_refresh_cookie(&refresh_token, refresh_ttl, secure))
        .cookie_0_18(build_csrf_cookie(&csrf_token, refresh_ttl, secure))
        .json(crate::api::response::success(AuthTokenResp {
            expires_in: auth_policy.access_token_ttl_secs,
        })))
}

#[cfg(test)]
mod tests;
