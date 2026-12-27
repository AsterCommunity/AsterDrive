//! Product-side CSRF and request-source checks for browser requests.
//!
//! Forge moved its CSRF middleware into `aster_forge_auth::browser::BrowserSessions` (#788); until
//! Drive adopts the browser session transport (#878) this module keeps the same checks and the
//! same product error codes. Remove it when #878 lands.

use actix_web::http::header;
use actix_web::{HttpMessage as _, HttpRequest, dev::ServiceRequest};

use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{Result, auth_forbidden_with_code, validation_error_with_code};

/// The double-submit CSRF cookie name.
pub const CSRF_COOKIE: &str = "aster_csrf";
/// The double-submit CSRF request header name.
pub const CSRF_HEADER: &str = "X-CSRF-Token";

const MAX_SOURCE_HEADER_LEN: usize = 2048;
const MAX_SEC_FETCH_SITE_LEN: usize = 64;

/// Whether source headers are required or only validated when present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestSourceMode {
    /// Accept requests without source headers, but validate them when present.
    OptionalWhenPresent,
    /// Require a trusted `Origin` or `Referer` header for unsafe cookie-authenticated actions.
    Required,
}

/// Whether `method` can mutate state and should be protected by CSRF checks: anything but the
/// safe methods of RFC 9110 §9.2.1.
#[must_use]
pub fn is_unsafe_method(method: impl AsRef<str>) -> bool {
    !matches!(method.as_ref(), "GET" | "HEAD" | "OPTIONS" | "TRACE")
}

/// Builds a URL-safe random CSRF token.
#[must_use]
pub fn build_csrf_token() -> String {
    use base64::Engine as _;
    use rand::RngExt as _;

    let mut bytes = [0_u8; 32];
    rand::rng().fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Validates a request's source headers against the request's own origin and the configured
/// public site origins.
///
/// # Errors
/// Returns the product forbidden/validation error for an untrusted or malformed source.
pub fn ensure_request_source_allowed(
    req: &HttpRequest,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    let own_origin = request_own_origin(req).ok_or_else(|| {
        auth_forbidden_with_code(
            ApiErrorCode::AuthRequestSourceUntrusted,
            "missing request host for the request source check",
        )
    })?;
    check_source(
        header_value(req, header::ORIGIN),
        header_value(req, header::REFERER),
        header_value(req, header::HeaderName::from_static("sec-fetch-site")),
        &own_origin,
        public_site_origins,
        mode,
    )
}

/// Validates the double-submit CSRF cookie and header of `req`.
///
/// # Errors
/// Returns the product forbidden error naming the missing or invalid CSRF value.
pub fn ensure_double_submit_token(req: &HttpRequest) -> Result<()> {
    let cookie = req.cookie(CSRF_COOKIE);
    let header = req
        .headers()
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok());
    check_token_values(
        cookie.as_ref().map(actix_web::cookie::Cookie::value),
        header,
    )
}

/// [`ensure_request_source_allowed`] for an actix [`ServiceRequest`] in middleware.
///
/// # Errors
/// As [`ensure_request_source_allowed`].
pub fn ensure_service_request_source_allowed(
    req: &ServiceRequest,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    ensure_request_source_allowed(req.request(), public_site_origins, mode)
}

/// [`ensure_double_submit_token`] for an actix [`ServiceRequest`] in middleware.
///
/// # Errors
/// As [`ensure_double_submit_token`].
pub fn ensure_service_double_submit_token(req: &ServiceRequest) -> Result<()> {
    ensure_double_submit_token(req.request())
}

fn header_value(req: &HttpRequest, name: header::HeaderName) -> Option<&str> {
    req.headers()
        .get(name)
        .map(|value| value.to_str().unwrap_or("\u{fffd}"))
}

fn request_own_origin(req: &HttpRequest) -> Option<String> {
    let host = req
        .headers()
        .get(header::HOST)
        .map(header::HeaderValue::as_bytes)
        .map(|value| std::str::from_utf8(value).unwrap_or("\u{fffd}"))
        .or_else(|| req.uri().authority().map(|authority| authority.as_str()))?;
    if let Some(scheme) = req
        .extensions()
        .get::<aster_forge_utils::url::RequestOrigin>()
        .and_then(aster_forge_utils::url::RequestOrigin::scheme)
    {
        if host.is_empty() || host.len() > 512 {
            return None;
        }
        return normalize_origin(&format!("{}://{host}", scheme.as_str()));
    }
    that_host_origin(host)
}

fn that_host_origin(host: &str) -> Option<String> {
    if host.is_empty() || host.len() > 512 {
        return None;
    }
    normalize_origin(&format!("https://{host}"))
        .or_else(|| normalize_origin(&format!("http://{host}")))
}

fn check_source(
    origin: Option<&str>,
    referer: Option<&str>,
    sec_fetch_site: Option<&str>,
    own_origin: &str,
    public_site_origins: &[String],
    mode: RequestSourceMode,
) -> Result<()> {
    let fetch_site = trimmed_header_value(sec_fetch_site)
        .map(|value| {
            if value.len() > MAX_SEC_FETCH_SITE_LEN {
                return Err(validation_error_with_code(
                    ApiErrorCode::ValidationRequestHeaderValueInvalid,
                    "Sec-Fetch-Site header is too long",
                ));
            }
            Ok(value.to_ascii_lowercase())
        })
        .transpose()?;

    if fetch_site.as_ref().is_some_and(|value| !value.is_ascii()) {
        return Err(validation_error_with_code(
            ApiErrorCode::ValidationRequestHeaderValueInvalid,
            "invalid Sec-Fetch-Site header",
        ));
    }
    if let Some("cross-site" | "none") = fetch_site.as_deref() {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRequestSourceUntrusted,
            "untrusted request source for cookie-authenticated action",
        ));
    }
    let same_site_fetch = fetch_site.as_deref() == Some("same-site");

    if let Some(origin) = trimmed_header_value(origin) {
        if origin.len() > MAX_SOURCE_HEADER_LEN {
            return Err(validation_error_with_code(
                ApiErrorCode::ValidationRequestOriginInvalid,
                "Origin header is too long",
            ));
        }
        let origin = normalize_origin(origin).ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::ValidationRequestOriginInvalid,
                "invalid Origin header",
            )
        })?;
        if origin_is_trusted(&origin, own_origin, public_site_origins) {
            return Ok(());
        }
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRequestOriginUntrusted,
            "untrusted request origin for cookie-authenticated action",
        ));
    }

    if let Some(referer) = trimmed_header_value(referer) {
        if referer.len() > MAX_SOURCE_HEADER_LEN {
            return Err(validation_error_with_code(
                ApiErrorCode::ValidationRequestRefererInvalid,
                "Referer header is too long",
            ));
        }
        let referer_origin = origin_from_url(referer).ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::ValidationRequestRefererInvalid,
                "invalid Referer header",
            )
        })?;
        if origin_is_trusted(&referer_origin, own_origin, public_site_origins) {
            return Ok(());
        }
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRequestRefererUntrusted,
            "untrusted request referer for cookie-authenticated action",
        ));
    }

    if same_site_fetch {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRequestSourceUntrusted,
            "missing trusted request source for same-site cookie-authenticated action",
        ));
    }

    match mode {
        RequestSourceMode::OptionalWhenPresent => Ok(()),
        RequestSourceMode::Required => Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRequestSourceMissing,
            "missing request source for cookie-authenticated action",
        )),
    }
}

fn normalize_origin(origin: &str) -> Option<String> {
    let validated = aster_forge_utils::url::normalize_origin(
        origin,
        aster_forge_utils::url::OriginWildcard::Refused,
    )
    .ok()?;
    url::Url::parse(&validated)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}

fn trimmed_header_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn origin_is_trusted(origin: &str, own_origin: &str, public_site_origins: &[String]) -> bool {
    origin == own_origin || public_site_origins.iter().any(|allowed| allowed == origin)
}

fn origin_from_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || scheme.len() > 16 {
        return None;
    }
    let authority = rest
        .split_once(['/', '?', '#'])
        .map_or(rest, |(authority, _)| authority);
    if authority.is_empty() || authority.len() > 512 + 16 {
        return None;
    }
    normalize_origin(&format!("{}://{authority}", scheme.to_ascii_lowercase()))
}

fn check_token_values(cookie: Option<&str>, header: Option<&str>) -> Result<()> {
    let cookie = cookie.ok_or_else(|| {
        auth_forbidden_with_code(ApiErrorCode::AuthCsrfCookieMissing, "missing CSRF cookie")
    })?;
    let header = header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            auth_forbidden_with_code(ApiErrorCode::AuthCsrfHeaderMissing, "missing CSRF header")
        })?;
    if !aster_forge_crypto::constant_time_eq(header.as_bytes(), cookie.as_bytes()) {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthCsrfTokenInvalid,
            "invalid CSRF token",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
