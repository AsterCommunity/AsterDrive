#![expect(
    dead_code,
    unused_imports,
    reason = "OAuth2 and OIDC test binaries reuse different subsets of this shared support module"
)]

use actix_web::{body::MessageBody, dev::ServiceResponse};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

pub mod oauth2;
pub mod oidc;

const EXTERNAL_AUTH_COOKIE_PREFIX: &str = "aster_external_auth_";
static EXTERNAL_AUTH_BINDING_COOKIES: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn external_auth_binding_cookie_from_response<B: MessageBody>(
    resp: &ServiceResponse<B>,
) -> String {
    let cookie = external_auth_binding_set_cookie(resp);
    format!("{}={}", cookie.name(), cookie.value())
}

pub fn external_auth_binding_set_cookie<B: MessageBody>(
    resp: &ServiceResponse<B>,
) -> actix_web::cookie_0_18::Cookie<'static> {
    resp.response()
        .cookies_0_18()
        .find(|cookie| cookie.name().starts_with(EXTERNAL_AUTH_COOKIE_PREFIX))
        .expect("external auth response should set a browser binding cookie")
        .into_owned()
}

pub fn remember_external_auth_binding(state: &str, cookie_header: String) {
    EXTERNAL_AUTH_BINDING_COOKIES
        .lock()
        .expect("external auth binding cookie map should lock")
        .insert(state.to_string(), cookie_header);
}

pub fn external_auth_binding_cookie_header(state: &str) -> String {
    EXTERNAL_AUTH_BINDING_COOKIES
        .lock()
        .expect("external auth binding cookie map should lock")
        .get(state)
        .cloned()
        .expect("external auth binding cookie should be remembered")
}

pub fn external_auth_binding_cookie_name(cookie_header: &str) -> &str {
    cookie_header
        .split_once('=')
        .map(|(name, _)| name)
        .expect("external auth binding cookie should contain a name")
}

pub fn assert_external_auth_binding_cookie_cleared<B: MessageBody>(resp: &ServiceResponse<B>) {
    let cookie = external_auth_binding_set_cookie(resp);
    assert_eq!(cookie.value(), "");
    assert_eq!(cookie.path(), Some("/api/v1/auth/external-auth"));
    assert!(cookie.http_only().unwrap_or(false));
    assert_eq!(
        cookie.same_site(),
        Some(actix_web::cookie_0_18::SameSite::Lax)
    );
    assert_eq!(cookie.max_age().map(|age| age.whole_seconds()), Some(0));
}

pub async fn finish_unified_external_auth_callback<S, B, E>(
    app: &S,
    state_value: &str,
) -> ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let callback =
        format!("/api/v1/auth/external-auth/callback?code=mock-code&state={state_value}");
    let req = actix_web::test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", external_auth_binding_cookie_header(state_value)))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    actix_web::test::call_service(app, req).await
}

// The HTTP test service has no browser cookie jar. Preserve recovery cookies explicitly so
// positive-path helpers model the same browser; rejection tests build raw requests without it.
static RECOVERY_COOKIES: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
pub fn remember_recovery_cookie(key: &str, cookie: String) {
    RECOVERY_COOKIES
        .lock()
        .unwrap()
        .insert(key.to_string(), cookie);
}
pub fn recovery_cookie(key: &str) -> String {
    RECOVERY_COOKIES
        .lock()
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}
