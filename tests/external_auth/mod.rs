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

const EXTERNAL_AUTH_COOKIE_MARKER: &str = "external-sign-in-";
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
) -> actix_web::cookie::Cookie<'static> {
    resp.response()
        .cookies()
        .find(|cookie| cookie.name().contains(EXTERNAL_AUTH_COOKIE_MARKER))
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
    assert_eq!(cookie.path(), Some("/"));
    assert!(cookie.http_only().unwrap_or(false));
    assert_eq!(cookie.same_site(), Some(actix_web::cookie::SameSite::Lax));
    assert_eq!(cookie.max_age().map(|age| age.whole_seconds()), Some(0));
}

/// The binding cookie a sign-in started with, remembered under the pending sign-in id the
/// callback redirect named, so the mailed-step helpers model the same browser.
pub fn remember_pending_binding(response_location: &str, state: &str) {
    let Ok(url) = reqwest::Url::parse(response_location) else {
        return;
    };
    if let Some((_, pending)) = url.query_pairs().find(|(key, _)| key == "pending") {
        remember_external_auth_binding(&pending, external_auth_binding_cookie_header(state));
    }
}

/// Inserts one Forge external identity row for tests that need a pre-linked account.
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture stamps a pre-linked Forge external identity row with the current wall clock"
)]
pub async fn insert_forge_identity(
    db: &sea_orm::DatabaseConnection,
    account_id: i64,
    provider_id: i64,
    identity_namespace: &str,
    subject: &str,
    email_snapshot: Option<&str>,
    display_name_snapshot: Option<&str>,
) -> aster_drive_model::entities::forge_external_auth_identities::Model {
    use sea_orm::ActiveModelTrait as _;
    use sea_orm::ActiveValue::Set;
    let now = chrono::Utc::now();
    aster_drive_model::entities::forge_external_auth_identities::ActiveModel {
        account_id: Set(account_id),
        provider_id: Set(provider_id),
        identity_namespace: Set(identity_namespace.to_string()),
        subject: Set(subject.to_string()),
        email_snapshot: Set(email_snapshot.map(str::to_string)),
        display_name_snapshot: Set(display_name_snapshot.map(str::to_string)),
        created_at: Set(now),
        updated_at: Set(now),
        last_login_at: Set(None),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("forge identity should insert")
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
    let resp = actix_web::test::call_service(app, req).await;
    if let Some(location) = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
    {
        remember_pending_binding(location, state_value);
    }
    resp
}

// The HTTP test service has no browser cookie jar. Preserve the pending sign-in id and binding
// cookie for the mailed link's token explicitly so positive-path helpers model the same browser.
static RECOVERY_COOKIES: LazyLock<Mutex<HashMap<String, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
pub fn remember_recovery_cookie(key: &str, pending_and_cookie: (String, String)) {
    RECOVERY_COOKIES
        .lock()
        .unwrap()
        .insert(key.to_string(), pending_and_cookie);
}
pub fn recovery_pending_cookie(key: &str) -> (String, String) {
    RECOVERY_COOKIES
        .lock()
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}
