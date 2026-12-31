//! 认证 API 路由：`external-auth`。
//!
//! External sign-in flows on Forge's external kernel: provider sign-in start and callback, the
//! mail step, the link page, and account link management. Cookie binding state lives in Forge's
//! cookie intents and raw `Cookie` headers; this module only renders the request's
//! `CookieTransport` and copies the answer's `Set-Cookie` headers onto responses.

#[cfg(all(debug_assertions, feature = "openapi"))]
use crate::api::response::ApiResponse;
use crate::config::site_url;
use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::auth::external::{
    self as external, ExternalAuthCallbackOutcome, ExternalAuthCallbackQuery,
    ExternalAuthEmailConfirmOutcome, ExternalAuthEmailVerificationConfirmRequest,
    ExternalAuthEmailVerificationStartRequest, ExternalAuthLoginAuditDetails,
    ExternalAuthPendingSignInQuery, ExternalAuthPendingSignInRequest, ExternalAuthRequestOrigin,
    ExternalAuthStartLoginRequest, ExternalAuthStartLoginResponse,
};
use crate::services::auth::kernel::COOKIE_PREFIX;
use crate::services::auth::local::{
    self, Claims, FactorCompletion, RequestClient, SessionDelivery, check_source,
};
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use actix_web::http::header::{self, HeaderName, HeaderValue};
use actix_web::{HttpRequest, HttpResponse, ResponseError as _, web};
use aster_forge_auth::cookies::{
    Answered, CookieHeaders, CookieIntent, CookiePrefix, CookieTransport,
};
use aster_forge_external_auth::provider::{
    ExternalAuthProviderKind, ExternalAuthProviderRegistry, default_registry,
};
use serde::Serialize;

/// Drive's cookie name prefix; Forge derives `[__Host-]drive-external-sign-in-*` from it.
const DRIVE_COOKIE_PREFIX: &str = COOKIE_PREFIX;

fn parse_provider_kind(value: &str) -> Result<ExternalAuthProviderKind> {
    value.parse().map_err(|()| {
        AsterError::record_not_found(format!("external auth provider kind '{value}'"))
    })
}

fn drive_cookie_prefix() -> CookiePrefix {
    #[expect(
        clippy::expect_used,
        reason = "the literal cookie prefix is a valid RFC 6265 token"
    )]
    CookiePrefix::new(DRIVE_COOKIE_PREFIX).expect("valid cookie prefix")
}

fn flow_transport(state: &PrimaryAppState, req: &HttpRequest) -> Result<CookieTransport> {
    let request_origin = site_url::request_origin(req)?;
    let public_origins = site_url::public_site_origins(state.runtime_config());
    Ok(CookieTransport::for_request(
        &request_origin,
        &public_origins,
        drive_cookie_prefix(),
    ))
}

fn cookie_header_values(req: &HttpRequest) -> Vec<&str> {
    req.headers()
        .get_all(header::COOKIE)
        .map(|value| value.to_str().unwrap_or("\u{fffd}"))
        .collect()
}

fn attach_cookie_intents(
    mut response: HttpResponse,
    transport: CookieTransport,
    cookies: &[CookieIntent],
) -> Result<HttpResponse> {
    for (name, value) in transport.response_headers(cookies) {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| AsterError::internal_error("invalid cookie response header name"))?;
        let header_value = HeaderValue::from_str(&value)
            .map_err(|_| AsterError::internal_error("invalid cookie response header value"))?;
        response.headers_mut().append(header_name, header_value);
    }
    Ok(response)
}

fn respond_flow_result<T: Serialize>(
    answer: Result<T>,
    transport: CookieTransport,
    cookies: &[CookieIntent],
) -> Result<HttpResponse> {
    match answer {
        Ok(body) => {
            let response = HttpResponse::Ok().json(crate::api::response::success(body));
            attach_cookie_intents(response, transport, cookies)
        }
        Err(error) => {
            let response = error.error_response();
            attach_cookie_intents(response, transport, cookies)
        }
    }
}

/// Lists the external auth providers enabled for public login.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/providers",
    tag = "auth",
    operation_id = "list_external_auth_providers",
    responses(
        (status = 200, description = "Enabled external auth providers", body = inline(ApiResponse<Vec<external::ExternalAuthPublicProvider>>)),
    ),
)]
pub async fn list_providers(state: web::Data<PrimaryAppState>) -> Result<HttpResponse> {
    let providers = external::list_public_providers(state.get_ref()).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(providers)))
}

/// Starts an external auth login: validates the CSRF source, starts the flow on Forge (which
/// answers the cookie intent binding it to this browser), and returns the provider authorization
/// URL.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/external-auth/{kind}/{provider}/start",
    tag = "auth",
    operation_id = "start_external_auth_login",
    params(
        ("kind" = String, Path, description = "External auth provider kind"),
        ("provider" = String, Path, description = "External auth provider key"),
    ),
    request_body = ExternalAuthStartLoginRequest,
    responses(
        (status = 200, description = "External auth authorization URL; the response sets Forge's sign-in cookie", body = inline(ApiResponse<external::ExternalAuthStartLoginResponse>)),
        (status = 400, description = "Invalid request"),
        (status = 404, description = "Provider not found"),
    ),
)]
pub async fn start_login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    body: web::Json<ExternalAuthStartLoginRequest>,
) -> Result<HttpResponse> {
    drop(check_source(
        state.get_ref(),
        &req,
        aster_forge_auth::browser::RequestSourceMode::Required,
    )?);
    let origin = ExternalAuthRequestOrigin::from_request(state.get_ref().runtime_config(), &req)?;
    let (kind, provider) = path.into_inner();
    let provider_kind = parse_provider_kind(&kind)?;
    let registry = req
        .app_data::<web::Data<ExternalAuthProviderRegistry>>()
        .map(|data| data.get_ref())
        .unwrap_or_else(|| default_registry());
    let transport = flow_transport(state.get_ref(), &req)?;
    let started = external::start_login(
        state.get_ref(),
        registry,
        origin,
        provider_kind,
        &provider,
        body.return_path.as_deref(),
    )
    .await?;
    let response = HttpResponse::Ok().json(crate::api::response::success(
        ExternalAuthStartLoginResponse {
            authorization_url: started.answer.authorization_url,
        },
    ));
    attach_cookie_intents(response, transport, &started.cookies)
}

/// OAuth callback endpoint for external auth login.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/callback",
    tag = "auth",
    operation_id = "finish_external_auth_login",
    params(ExternalAuthCallbackQuery),
    responses(
        (status = 302, description = "External auth callback completed and redirected"),
        (status = 302, description = "Invalid external auth callback redirected to login"),
    ),
)]
pub async fn finish_login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    query: web::Query<ExternalAuthCallbackQuery>,
) -> Result<HttpResponse> {
    finish_login_for_route(state, req, query, None).await
}

// TODO(v1.0.0): Remove this route after administrators have migrated provider registrations.
/// Legacy per-provider OAuth callback endpoint kept for old provider registrations; it checks
/// the callback's flow provider against the path segments and otherwise behaves like the unified
/// callback.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/{kind}/{provider}/callback",
    tag = "auth",
    operation_id = "finish_external_auth_login_legacy",
    params(
        ("kind" = String, Path, description = "External auth provider kind"),
        ("provider" = String, Path, description = "External auth provider key"),
        ExternalAuthCallbackQuery,
    ),
    responses(
        (status = 302, description = "Legacy external auth callback completed and redirected"),
        (status = 302, description = "Invalid external auth callback redirected to login"),
    ),
)]
pub async fn finish_legacy_login(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    path: web::Path<(String, String)>,
    query: web::Query<ExternalAuthCallbackQuery>,
) -> Result<HttpResponse> {
    finish_login_for_route(state, req, query, Some(path.into_inner())).await
}

async fn finish_login_for_route(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    query: web::Query<ExternalAuthCallbackQuery>,
    legacy_path: Option<(String, String)>,
) -> Result<HttpResponse> {
    let audit_info = AuditRequestInfo::from_request(&req);
    let transport = flow_transport(state.get_ref(), &req)?;
    let callback_route = match legacy_path {
        Some((kind, provider_key)) => {
            let provider_kind = match parse_provider_kind(&kind) {
                Ok(provider_kind) => provider_kind,
                Err(error) => {
                    let response = error_redirect_response(state.get_ref(), &error);
                    return attach_cookie_intents(response, transport, &[]);
                }
            };
            external::ExternalAuthCallbackRoute::Legacy {
                provider_kind,
                provider_key,
            }
        }
        None => external::ExternalAuthCallbackRoute::Unified,
    };
    let registry = req
        .app_data::<web::Data<ExternalAuthProviderRegistry>>()
        .map(|data| data.get_ref())
        .unwrap_or_else(|| default_registry());
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let finished = external::finish_callback(
        state.get_ref(),
        registry,
        callback_route,
        &query,
        cookies,
        &audit_info,
    )
    .await;
    let Answered { answer, cookies } = match finished {
        Ok(finished) => finished,
        Err(error) => {
            let response = error_redirect_response(state.get_ref(), &error);
            return attach_cookie_intents(response, transport, &[]);
        }
    };
    let response = match answer {
        Ok(ExternalAuthCallbackOutcome::SignedIn(signed_in)) => {
            let audit_ctx = audit_info.to_context(signed_in.user.id);
            audit_external_login(
                state.get_ref(),
                &audit_ctx,
                &signed_in.provider_key,
                &signed_in.issuer,
                &signed_in.subject,
                signed_in.created,
            )
            .await;
            let client = RequestClient::of(&req)?;
            let return_path = signed_in.return_path.clone();
            let first_factor = signed_in.first_factor;
            let checked = signed_in.checked;
            match local::complete_first_factor(
                state.get_ref(),
                &first_factor,
                local::FactorRecheck::Nothing,
                SessionDelivery::Browser(checked),
                &client,
                &audit_info,
            )
            .await?
            {
                FactorCompletion::SignedIn(session) => {
                    let target = restricted_redirect(&session).unwrap_or(return_path.as_str());
                    let redirect_url =
                        site_url::public_app_url_or_path(state.runtime_config(), target);
                    let response = HttpResponse::Found()
                        .append_header((header::LOCATION, redirect_url))
                        .finish();
                    attach_cookie_intents(response, transport, session.cookies())?
                }
                FactorCompletion::MfaRequired(pending) => {
                    let methods = pending
                        .methods
                        .iter()
                        .map(|method| method.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let path = format!(
                        "/login?mfa=required&flow={}&expires_in={}&methods={}&return_path={}",
                        urlencoding::encode(&pending.flow_token),
                        pending.expires_in,
                        urlencoding::encode(&methods),
                        urlencoding::encode(&return_path)
                    );
                    let redirect_url =
                        site_url::public_app_url_or_path(state.runtime_config(), &path);
                    let response = HttpResponse::Found()
                        .append_header((header::LOCATION, redirect_url))
                        .finish();
                    attach_cookie_intents(response, transport, &[pending.cookie])?
                }
                FactorCompletion::Refused => error_redirect_response(
                    state.get_ref(),
                    &AsterError::auth_invalid_credentials("account unavailable"),
                ),
            }
        }
        Ok(ExternalAuthCallbackOutcome::SignInToLink {
            pending,
            return_path,
        }) => page_redirect_response(
            state.get_ref(),
            "link_required",
            Some(pending.as_str()),
            &return_path,
        ),
        Ok(ExternalAuthCallbackOutcome::VerificationRequired {
            pending,
            return_path,
        }) => page_redirect_response(
            state.get_ref(),
            "email_required",
            Some(pending.as_str()),
            &return_path,
        ),
        Err(error) => error_redirect_response(state.get_ref(), &error),
    };
    attach_cookie_intents(response, transport, &cookies)
}

async fn audit_external_login(
    state: &PrimaryAppState,
    audit_ctx: &AuditContext,
    provider_key: &str,
    issuer: &str,
    subject: &str,
    created: bool,
) {
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::UserExternalAuthLogin,
        audit::AuditEntityType::ExternalAuthIdentity,
        None,
        Some(provider_key),
        || {
            audit::details(ExternalAuthLoginAuditDetails {
                provider_key,
                issuer,
                subject,
                linked: created,
                auto_provisioned: created,
            })
        },
    )
    .await;
}

/// Queues the email verification mail for a pending external auth sign-in.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/external-auth/email-verification/start",
    tag = "auth",
    operation_id = "start_external_auth_email_verification",
    request_body = ExternalAuthEmailVerificationStartRequest,
    responses(
        (status = 200, description = "External auth email verification email queued", body = inline(ApiResponse<external::ExternalAuthEmailVerificationStartResponse>)),
        (status = 400, description = "Invalid flow or email"),
        (status = 403, description = "External auth linking or registration is not allowed"),
    ),
)]
pub async fn start_email_verification(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ExternalAuthEmailVerificationStartRequest>,
) -> Result<HttpResponse> {
    drop(check_source(
        state.get_ref(),
        &req,
        aster_forge_auth::browser::RequestSourceMode::Required,
    )?);
    let audit_info = AuditRequestInfo::from_request(&req);
    let transport = flow_transport(state.get_ref(), &req)?;
    let request_origin = site_url::request_origin(&req)?;
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let Answered {
        answer,
        cookies: intents,
    } = external::start_email_verification(
        state.get_ref(),
        body.into_inner(),
        cookies,
        &request_origin,
        &audit_info,
    )
    .await?;
    respond_flow_result(answer, transport, &intents)
}

/// Confirms the emailed verification link in the browser that started the sign-in.
#[aster_forge_api_docs_macros::path(
    post,
    path = "/api/v1/auth/external-auth/email-verification/confirm",
    tag = "auth",
    operation_id = "confirm_external_auth_email_verification",
    request_body = ExternalAuthEmailVerificationConfirmRequest,
    responses(
        (status = 302, description = "Email verified: signed in and redirected, sent to the link page, or returned to login"),
        (status = 403, description = "Provider disabled or policy refused"),
    ),
)]
pub async fn confirm_email_verification(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ExternalAuthEmailVerificationConfirmRequest>,
) -> Result<HttpResponse> {
    let checked = check_source(
        state.get_ref(),
        &req,
        aster_forge_auth::browser::RequestSourceMode::Required,
    )?;
    let audit_info = AuditRequestInfo::from_request(&req);
    let transport = flow_transport(state.get_ref(), &req)?;
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let Answered {
        answer,
        cookies: intents,
    } = external::confirm_email_verification(
        state.get_ref(),
        body.into_inner(),
        cookies,
        &audit_info,
    )
    .await?;
    let response = match answer {
        Ok(ExternalAuthEmailConfirmOutcome::SignedIn(signed_in)) => {
            let audit_ctx = audit_info.to_context(signed_in.user.id);
            audit_external_login(
                state.get_ref(),
                &audit_ctx,
                &signed_in.provider_key,
                &signed_in.issuer,
                &signed_in.subject,
                signed_in.created,
            )
            .await;
            let client = RequestClient::of(&req)?;
            let mut issued_intents = intents;
            let response = match local::complete_first_factor(
                state.get_ref(),
                &signed_in.first_factor,
                local::FactorRecheck::Nothing,
                SessionDelivery::Browser(checked),
                &client,
                &audit_info,
            )
            .await?
            {
                FactorCompletion::SignedIn(session) => {
                    let target =
                        restricted_redirect(&session).unwrap_or(signed_in.return_path.as_str());
                    let redirect_url =
                        site_url::public_app_url_or_path(state.runtime_config(), target);
                    issued_intents.extend_from_slice(session.cookies());
                    HttpResponse::Found()
                        .append_header((header::LOCATION, redirect_url))
                        .finish()
                }
                FactorCompletion::MfaRequired(pending) => {
                    let methods = pending
                        .methods
                        .iter()
                        .map(|method| method.as_str())
                        .collect::<Vec<_>>()
                        .join(",");
                    let path = format!(
                        "/login?mfa=required&flow={}&expires_in={}&methods={}&return_path={}",
                        urlencoding::encode(&pending.flow_token),
                        pending.expires_in,
                        urlencoding::encode(&methods),
                        urlencoding::encode(&signed_in.return_path)
                    );
                    let redirect_url =
                        site_url::public_app_url_or_path(state.runtime_config(), &path);
                    issued_intents.push(pending.cookie);
                    HttpResponse::Found()
                        .append_header((header::LOCATION, redirect_url))
                        .finish()
                }
                FactorCompletion::Refused => error_redirect_response(
                    state.get_ref(),
                    &AsterError::auth_invalid_credentials("account unavailable"),
                ),
            };
            attach_cookie_intents(response, transport, &issued_intents)?
        }
        Ok(ExternalAuthEmailConfirmOutcome::SignInToLink {
            pending,
            return_path,
        }) => {
            let response = page_redirect_response(
                state.get_ref(),
                "link_required",
                Some(pending.as_str()),
                &return_path,
            );
            attach_cookie_intents(response, transport, &intents)?
        }
        Ok(ExternalAuthEmailConfirmOutcome::PasteInStartingWindow) => {
            let response =
                login_status_redirect_response(state.get_ref(), "email_verification_invalid");
            attach_cookie_intents(response, transport, &intents)?
        }
        Err(AsterError::ContactVerificationInvalid(_)) => {
            let response =
                login_status_redirect_response(state.get_ref(), "email_verification_invalid");
            attach_cookie_intents(response, transport, &intents)?
        }
        Err(AsterError::ContactVerificationExpired(_)) => {
            let response =
                login_status_redirect_response(state.get_ref(), "email_verification_expired");
            attach_cookie_intents(response, transport, &intents)?
        }
        Err(error) => respond_flow_result::<()>(Err(error), transport, &intents)?,
    };
    Ok(response)
}

/// Lists the external auth identities linked to the current account.
#[aster_forge_api_docs_macros::path(
    get,
    path = "/api/v1/auth/external-auth/links",
    tag = "auth",
    operation_id = "list_external_auth_links",
    responses(
        (status = 200, description = "Linked external auth identities", body = inline(ApiResponse<Vec<external::ExternalAuthLinkInfo>>)),
        (status = 401, description = "Not authenticated"),
    ),
    security(("bearer" = [])),
)]
pub async fn list_links(
    state: web::Data<PrimaryAppState>,
    claims: web::ReqData<Claims>,
) -> Result<HttpResponse> {
    let links = external::list_links(state.get_ref(), claims.user_id).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(links)))
}

/// Unlinks an external auth identity from the current account and records the change in the
/// audit log.
#[aster_forge_api_docs_macros::path(
    delete,
    path = "/api/v1/auth/external-auth/links/{id}",
    tag = "auth",
    operation_id = "delete_external_auth_link",
    params(("id" = i64, Path, description = "External auth identity link ID")),
    responses(
        (status = 200, description = "External auth identity unlinked"),
        (status = 401, description = "Not authenticated"),
        (status = 404, description = "External auth identity link not found"),
    ),
    security(("bearer" = [])),
)]
pub async fn delete_link(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    path: web::Path<i64>,
) -> Result<HttpResponse> {
    let id = path.into_inner();
    let audit_info = AuditRequestInfo::from_request(&req);
    if !external::delete_link_for_request(state.get_ref(), &req, id, &audit_info).await? {
        return Err(AsterError::record_not_found(format!(
            "external auth identity link #{id}"
        )));
    }
    Ok(HttpResponse::Ok().json(crate::api::response::empty_success()))
}

/// Describes the pending external sign-in for the signed-in account's link page.
pub async fn describe_link(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    query: web::Query<ExternalAuthPendingSignInQuery>,
) -> Result<HttpResponse> {
    let live = local::current_live(state.get_ref(), &req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        local::session_proof_error(error, "a restricted session cannot link external accounts")
    })?;
    let transport = flow_transport(state.get_ref(), &req)?;
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let description =
        external::describe_link(state.get_ref(), &proof, &query.pending, cookies).await?;
    Ok(HttpResponse::Ok().json(crate::api::response::success(description)))
}

/// Links the pending external sign-in to the signed-in account.
pub async fn complete_link(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ExternalAuthPendingSignInRequest>,
) -> Result<HttpResponse> {
    drop(check_source(
        state.get_ref(),
        &req,
        aster_forge_auth::browser::RequestSourceMode::OptionalWhenPresent,
    )?);
    let live = local::current_live(state.get_ref(), &req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        local::session_proof_error(error, "a restricted session cannot link external accounts")
    })?;
    let transport = flow_transport(state.get_ref(), &req)?;
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let audit_info = AuditRequestInfo::from_request(&req);
    let answered =
        external::complete_link(state.get_ref(), &proof, &body.pending, cookies, &audit_info)
            .await?;
    respond_flow_result(answered.answer, transport, &answered.cookies)
}

/// Declines the pending external sign-in on the link page.
pub async fn decline_link(
    state: web::Data<PrimaryAppState>,
    req: HttpRequest,
    body: web::Json<ExternalAuthPendingSignInRequest>,
) -> Result<HttpResponse> {
    drop(check_source(
        state.get_ref(),
        &req,
        aster_forge_auth::browser::RequestSourceMode::OptionalWhenPresent,
    )?);
    let transport = flow_transport(state.get_ref(), &req)?;
    let cookie_values = cookie_header_values(&req);
    let cookies = CookieHeaders::new(&cookie_values, transport);
    let answered = external::decline_link(state.get_ref(), &body.pending, cookies).await?;
    respond_flow_result(answered.answer, transport, &answered.cookies)
}

fn restricted_redirect(session: &local::PanelSession) -> Option<&'static str> {
    match session.auth_token_status() {
        local::AuthTokenStatus::Authenticated => None,
        local::AuthTokenStatus::PasswordChangeRequired => Some("/force-password-change"),
        local::AuthTokenStatus::AccessReviewRequired => Some("/reset-password?review=required"),
    }
}

fn page_redirect_response(
    state: &PrimaryAppState,
    status: &str,
    pending: Option<&str>,
    return_path: &str,
) -> HttpResponse {
    let mut path = format!("/login?external_auth={}", urlencoding::encode(status));
    if let Some(pending) = pending {
        path.push_str("&pending=");
        path.push_str(&urlencoding::encode(pending));
    }
    path.push_str("&return_path=");
    path.push_str(&urlencoding::encode(return_path));
    let redirect_url = site_url::public_app_url_or_path(state.runtime_config(), &path);
    HttpResponse::Found()
        .append_header((header::LOCATION, redirect_url))
        .finish()
}

fn login_status_redirect_response(state: &PrimaryAppState, status: &str) -> HttpResponse {
    let path = format!("/login?external_auth={}", urlencoding::encode(status));
    let redirect_url = site_url::public_app_url_or_path(state.runtime_config(), &path);
    HttpResponse::Found()
        .append_header((header::LOCATION, redirect_url))
        .finish()
}

fn error_redirect_response(state: &PrimaryAppState, error: &AsterError) -> HttpResponse {
    tracing::warn!(error = ?error.to_string(), "external auth callback failed");
    let path = if error.http_status().is_server_error() {
        "/login?external_auth=error".to_string()
    } else {
        format!(
            "/login?external_auth=error&code={}",
            error.client_api_error_code().as_str()
        )
    };
    let redirect_url = site_url::public_app_url_or_path(state.runtime_config(), &path);
    HttpResponse::Found()
        .append_header((header::LOCATION, redirect_url))
        .finish()
}
