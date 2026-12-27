//! Request facts Drive's local auth layer reads once per HTTP request: the resolved client
//! address, origin and user agent for Forge's account flows, the browser transport helpers, and
//! the error mapping for a refused browser request.

use std::net::IpAddr;

use actix_web::http::header;
use actix_web::{HttpMessage as _, HttpRequest, HttpResponse, HttpResponseBuilder};
use aster_forge_auth::browser::{BrowserRefusal, BrowserSessions, SourceChecked};
use aster_forge_auth::cookies::CookieIntent;
use aster_forge_middleware::browser::BrowserHeaders;
use aster_forge_utils::net::{ClientAddress, OriginFields, Scheme, TrustedProxies};
use aster_forge_utils::url::RequestOrigin;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::RuntimeConfig;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;

/// Which credential a request authenticated with, for deciding how a freshly issued session is
/// delivered (browser cookies or tokens in the response body).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthCredential {
    /// A browser session cookie.
    Cookie,
    /// `Authorization: Bearer`.
    Bearer,
}

/// The client of one request: Forge's resolved address (the login backoff and session extras
/// key) and the user agent.
#[derive(Clone, Debug)]
pub struct RequestClient {
    /// Resolved client address.
    pub address: ClientAddress,
    /// Request user agent, if present.
    pub user_agent: Option<String>,
}

impl RequestClient {
    /// Reads the client address and user agent of `req`.
    ///
    /// # Errors
    ///
    /// An internal error when `ClientAddressMiddleware` is missing.
    pub fn of(req: &HttpRequest) -> Result<Self> {
        let address = req
            .extensions()
            .get::<ClientAddress>()
            .copied()
            .ok_or_else(|| {
                AsterError::internal_error(
                    "the request has no client address: ClientAddressMiddleware is missing",
                )
            })?;
        Ok(Self {
            address,
            user_agent: req
                .headers()
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        })
    }

    /// The synthetic client used by service-level callers and tests that only pass an IP and a
    /// user agent.
    #[must_use]
    pub fn synthetic(ip_address: Option<&str>, user_agent: Option<&str>) -> Self {
        let ip: IpAddr = ip_address
            .and_then(|value| value.parse().ok())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        let address =
            TrustedProxies::default().client_address(ip, std::iter::empty::<Option<&str>>());
        Self {
            address,
            user_agent: user_agent.map(str::to_string),
        }
    }

    /// The client address as the session extras store it.
    #[must_use]
    pub fn ip_text(&self) -> String {
        self.address.ip().to_string()
    }
}

/// The request's resolved origin.
///
/// # Errors
///
/// An internal error when `ClientAddressMiddleware` is missing.
pub fn request_origin(req: &HttpRequest) -> Result<RequestOrigin> {
    crate::config::site_url::request_origin(req)
}

/// A synthetic request origin for service-level callers and tests: the first configured public
/// origin, else `http://localhost`.
#[must_use]
pub fn synthetic_request_origin(runtime_config: &RuntimeConfig) -> RequestOrigin {
    let configured = crate::config::site_url::public_site_url(runtime_config);
    let (scheme, host) = configured
        .as_deref()
        .and_then(|origin| origin.split_once("://"))
        .map_or(("http", "localhost"), |(scheme, host)| {
            (if scheme == "https" { "https" } else { "http" }, host)
        });
    let scheme = if scheme == "https" {
        Scheme::Https
    } else {
        Scheme::Http
    };
    TrustedProxies::default().request_origin(
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        OriginFields {
            scheme,
            host: Some(host),
            forwarded_proto: None,
            forwarded_host: None,
        },
    )
}

/// Whether the request asked for credentials in the response body instead of cookies.
#[must_use]
pub fn wants_bearer_tokens(req: &HttpRequest) -> bool {
    req.headers().contains_key(header::AUTHORIZATION)
}

/// The credential kind a signed-in request used, from the auth middleware.
#[must_use]
pub fn auth_credential(req: &HttpRequest) -> AuthCredential {
    req.extensions()
        .get::<AuthCredential>()
        .copied()
        .unwrap_or(AuthCredential::Cookie)
}

/// Maps a refused browser request to Drive's stable `403` error.
#[must_use]
pub fn refusal_error(refusal: BrowserRefusal) -> AsterError {
    match refusal {
        BrowserRefusal::CsrfMissing => auth_forbidden_with_code(
            ApiErrorCode::AuthCsrfCookieMissing,
            "the CSRF token is missing",
        ),
        BrowserRefusal::CsrfInvalid => auth_forbidden_with_code(
            ApiErrorCode::AuthCsrfTokenInvalid,
            "the CSRF token is invalid",
        ),
        BrowserRefusal::UntrustedSource | BrowserRefusal::MalformedSource => {
            auth_forbidden_with_code(
                ApiErrorCode::AuthRequestSourceUntrusted,
                "the request does not come from a trusted origin",
            )
        }
    }
}

/// Checks `req`'s source with Forge's browser transport and returns the proof cookies need.
///
/// # Errors
///
/// The `403` answer of a refused source or CSRF token, or an internal error without the
/// request's origin.
pub fn check_source<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    mode: aster_forge_auth::browser::RequestSourceMode,
) -> Result<SourceChecked> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    browser(state)
        .check_source(&headers.request(), mode)
        .map_err(refusal_error)
}

/// The browser session transport built for the current public origins.
#[must_use]
pub fn browser<S: SharedRuntimeState>(state: &S) -> BrowserSessions {
    state.account_kernel().browser(state.runtime_config())
}

/// Copies Forge's cookie intents onto `builder` using the request's own transport (scheme,
/// configured origins, prefix); Forge adds `Cache-Control: no-store`.
///
/// # Errors
///
/// An internal error when the request has no resolved origin.
pub fn with_cookies<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    mut builder: HttpResponseBuilder,
    cookies: &[CookieIntent],
) -> Result<HttpResponseBuilder> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    for (name, value) in browser(state)
        .transport(&headers.request())
        .response_headers(cookies)
    {
        builder.append_header((name, value));
    }
    Ok(builder)
}

/// The rendered cookie headers for `cookies`.
///
/// # Errors
///
/// An internal error when the request has no resolved origin.
pub fn cookie_headers<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    cookies: &[CookieIntent],
) -> Result<Vec<(&'static str, String)>> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    Ok(browser(state)
        .transport(&headers.request())
        .response_headers(cookies))
}

/// Renders a JSON success body with `cookies` set on the response.
///
/// # Errors
///
/// An internal error when the request has no resolved origin.
pub fn json_with_cookies<S: SharedRuntimeState, T: serde::Serialize>(
    state: &S,
    req: &HttpRequest,
    cookies: &[CookieIntent],
    body: T,
) -> Result<HttpResponse> {
    Ok(with_cookies(state, req, HttpResponse::Ok(), cookies)?
        .json(crate::api::response::success(body)))
}

/// Extracts the bare secret from a mailed link URL (`...#token=SECRET[&pending=...]`) or an old
/// query URL, returning raw tokens unchanged. The fragment never reaches a server, so accepting
/// the full mailed URL here only helps tests and legacy links; pages parse the fragment
/// themselves.
#[must_use]
pub fn normalize_link_token(input: &str) -> &str {
    let input = input.trim();
    if let Some((_, rest)) = input.split_once("#token=") {
        return rest.split('&').next().unwrap_or(rest);
    }
    if let Some((_, rest)) = input.split_once("?token=") {
        return rest.split('&').next().unwrap_or(rest);
    }
    input
}
