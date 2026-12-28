#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
pub mod dex;
pub mod mock;

pub use dex::{
    DEX_TEST_IMAGE_TAG, DEX_TEST_USER_EMAIL, DEX_TEST_USER_SUBJECT, complete_dex_password_login,
    dex_config, reserve_localhost_port, wait_for_dex_discovery,
};
pub use mock::start_mock_external_auth_provider;

use actix_web::{body::MessageBody, dev::ServiceResponse, test};
use aster_drive::runtime::SharedRuntimeState;
use aster_drive_model::entities::{external_auth_provider, user};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait, IntoActiveModel};
use serde_json::Value;
use std::time::Duration as StdDuration;

use crate::common;
use crate::external_auth::{
    external_auth_binding_cookie_from_response, external_auth_binding_cookie_header,
    remember_external_auth_binding,
};

pub const TEST_BROWSER_ORIGIN: &str = "http://localhost:8080";
pub const TEST_CLIENT_ID: &str = "aster-test-client";
const MOCK_AUTHORIZE_TIMEOUT: StdDuration = StdDuration::from_secs(5);

pub async fn request_mock_authorize(auth_url: &str) {
    let client = aster_forge_http::HttpClient::builder()
        .timeout(MOCK_AUTHORIZE_TIMEOUT)
        .build()
        .expect("mock authorize reqwest client should build");
    client
        .get(auth_url)
        .send()
        .await
        .expect("mock authorize request should succeed");
}

pub async fn create_external_auth_provider<S, B, E>(
    app: &S,
    admin_token: &str,
    issuer_url: &str,
    enabled: bool,
    auto_provision_enabled: bool,
) -> Value
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let mut options = TestOidcProviderOptions::mock(issuer_url);
    options.enabled = enabled;
    options.auto_provision_enabled = auto_provision_enabled;
    create_external_auth_provider_with(app, admin_token, options).await
}

pub async fn create_external_auth_provider_key<S, B, E>(
    app: &S,
    admin_token: &str,
    issuer_url: &str,
    enabled: bool,
    auto_provision_enabled: bool,
) -> String
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let created = create_external_auth_provider(
        app,
        admin_token,
        issuer_url,
        enabled,
        auto_provision_enabled,
    )
    .await;
    created_provider_key(&created)
}

pub async fn create_external_auth_provider_with_key<S, B, E>(
    app: &S,
    admin_token: &str,
    options: TestOidcProviderOptions,
) -> String
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let created = create_external_auth_provider_with(app, admin_token, options).await;
    created_provider_key(&created)
}

pub struct TestOidcProviderOptions {
    pub display_name_prefix: String,
    pub issuer_url: String,
    pub enabled: bool,
    pub auto_provision_enabled: bool,
    pub auto_link_verified_email_enabled: bool,
    pub require_email_verified: bool,
    pub email_verified_claim: Option<String>,
    pub allowed_domains: Vec<String>,
}

impl TestOidcProviderOptions {
    pub fn mock(issuer_url: &str) -> Self {
        Self {
            display_name_prefix: "mock".to_string(),
            issuer_url: issuer_url.to_string(),
            enabled: true,
            auto_provision_enabled: false,
            auto_link_verified_email_enabled: false,
            require_email_verified: true,
            email_verified_claim: None,
            allowed_domains: vec!["example.com".to_string()],
        }
    }
}

pub async fn create_external_auth_provider_with<S, B, E>(
    app: &S,
    admin_token: &str,
    options: TestOidcProviderOptions,
) -> Value
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(admin_token)))
        .insert_header(common::csrf_header_for(admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "callback_mode": "legacy",
            "display_name": format!("{} OIDC", options.display_name_prefix),
            "icon_url": "/static/external-auth/mock.svg",
            "issuer_url": options.issuer_url,
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
            "enabled": options.enabled,
            "auto_provision_enabled": options.auto_provision_enabled,
            "auto_link_verified_email_enabled": options.auto_link_verified_email_enabled,
            "require_email_verified": options.require_email_verified,
            "email_verified_claim": options.email_verified_claim,
            "allowed_domains": options.allowed_domains
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 201);
    test::read_body_json(resp).await
}

pub fn created_provider_key(created: &Value) -> String {
    created["data"]["key"]
        .as_str()
        .expect("provider key should be returned")
        .to_string()
}

pub fn external_auth_provider_model(
    key: &str,
    issuer_url: &str,
    enabled: bool,
) -> external_auth_provider::ActiveModel {
    oidc_external_auth_provider_model(key, issuer_url, enabled, "openid email profile")
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture seeds an OIDC external auth provider row with the current wall clock"
)]
fn oidc_external_auth_provider_model(
    key: &str,
    issuer_url: &str,
    enabled: bool,
    scopes: &str,
) -> external_auth_provider::ActiveModel {
    let now = Utc::now();
    external_auth_provider::ActiveModel {
        key: Set(key.to_string()),
        display_name: Set(format!("{key} provider")),
        icon_url: Set(None),
        provider_kind: Set(aster_forge_external_auth::provider::ExternalAuthProviderKind::Oidc),
        protocol: Set(aster_forge_external_auth::provider::ExternalAuthProtocol::Oidc),
        options: Set(
            aster_drive_model::types::external_auth_provider::StoredExternalAuthProviderOptions::empty(),
        ),
        issuer_url: Set(Some(issuer_url.to_string())),
        authorization_url: Set(None),
        token_url: Set(None),
        userinfo_url: Set(None),
        client_id: Set(TEST_CLIENT_ID.to_string()),
        client_secret: Set(None),
        scopes: Set(scopes.to_string()),
        enabled: Set(enabled),
        auto_provision_enabled: Set(false),
        auto_link_verified_email_enabled: Set(false),
        require_email_verified: Set(true),
        subject_claim: Set(None),
        username_claim: Set(None),
        display_name_claim: Set(None),
        email_claim: Set(None),
        email_verified_claim: Set(None),
        groups_claim: Set(None),
        avatar_url_claim: Set(None),
        allowed_domains: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
}

pub fn microsoft_external_auth_provider_model(
    key: &str,
    issuer_url: &str,
    enabled: bool,
) -> external_auth_provider::ActiveModel {
    external_auth_provider::ActiveModel {
        provider_kind: Set(aster_forge_external_auth::provider::ExternalAuthProviderKind::Microsoft),
        options: Set(
            aster_drive_model::types::external_auth_provider::StoredExternalAuthProviderOptions::empty(),
        ),
        scopes: Set("openid profile email".to_string()),
        require_email_verified: Set(false),
        subject_claim: Set(Some("sub".to_string())),
        display_name_claim: Set(Some("name".to_string())),
        email_claim: Set(Some("email".to_string())),
        email_verified_claim: Set(None),
        avatar_url_claim: Set(None),
        ..oidc_external_auth_provider_model(key, issuer_url, enabled, "openid profile email")
    }
}

pub fn configure_oidc_public_site_url(state: &aster_drive::runtime::PrimaryAppState) {
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["http://localhost:8080"]"#,
    ));
}

pub async fn start_oidc_login<S, B, E>(
    app: &S,
    mock_provider: &mock::MockOidcProvider,
    provider_key: &str,
    return_path: &str,
) -> String
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": return_path }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let binding_cookie = external_auth_binding_cookie_from_response(&resp);
    let body: Value = test::read_body_json(resp).await;
    let auth_url = body["data"]["authorization_url"]
        .as_str()
        .expect("authorization url should be returned");
    request_mock_authorize(auth_url).await;
    let state = mock_provider.last_authorize_request().state;
    remember_external_auth_binding(&state, binding_cookie);
    state
}

pub async fn start_microsoft_login<S, B, E>(
    app: &S,
    mock_provider: &mock::MockOidcProvider,
    provider_key: &str,
    return_path: &str,
) -> String
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/microsoft/{provider_key}/start"
        ))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": return_path }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    let binding_cookie = external_auth_binding_cookie_from_response(&resp);
    let body: Value = test::read_body_json(resp).await;
    let auth_url = body["data"]["authorization_url"]
        .as_str()
        .expect("authorization url should be returned");
    request_mock_authorize(auth_url).await;
    let state = mock_provider.last_authorize_request().state;
    remember_external_auth_binding(&state, binding_cookie);
    state
}

pub async fn finish_oidc_callback<S, B, E>(
    app: &S,
    provider_key: &str,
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
    let callback = format!(
        "/api/v1/auth/external-auth/oidc/{provider_key}/callback?code=mock-code&state={state_value}"
    );
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", external_auth_binding_cookie_header(state_value)))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let resp = test::call_service(app, req).await;
    if let Some(location) = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
    {
        super::remember_pending_binding(location, state_value);
    }
    resp
}

pub async fn finish_microsoft_callback<S, B, E>(
    app: &S,
    provider_key: &str,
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
    let callback = format!(
        "/api/v1/auth/external-auth/microsoft/{provider_key}/callback?code=mock-code&state={state_value}"
    );
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", external_auth_binding_cookie_header(state_value)))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let resp = test::call_service(app, req).await;
    if let Some(location) = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
    {
        super::remember_pending_binding(location, state_value);
    }
    resp
}

pub fn assert_oidc_error_redirect<B>(resp: &ServiceResponse<B>) {
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("OIDC error redirect location should exist");
    assert!(location.starts_with("http://localhost:8080/login?external_auth=error"));
    assert!(common::extract_cookie(resp, "drive-access").is_none());
    assert!(common::extract_cookie(resp, "drive-refresh").is_none());
}

pub fn oidc_link_required_pending<B: MessageBody>(resp: &ServiceResponse<B>) -> String {
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("OIDC link required redirect location should exist");
    assert!(
        location.starts_with("http://localhost:8080/login?external_auth=link_required"),
        "unexpected location: {location}"
    );
    assert!(common::extract_cookie(resp, "drive-access").is_none());
    assert!(common::extract_cookie(resp, "drive-refresh").is_none());
    let parsed = reqwest::Url::parse(location).expect("redirect location should parse");
    parsed
        .query_pairs()
        .find(|(key, _)| key == "pending")
        .map(|(_, value)| value.into_owned())
        .expect("link required redirect should include pending sign-in id")
}

pub fn oidc_email_required_flow<B>(resp: &ServiceResponse<B>) -> String {
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("OIDC email required redirect location should exist");
    assert!(location.starts_with("http://localhost:8080/login?external_auth=email_required"));
    assert!(common::extract_cookie(resp, "drive-access").is_none());
    assert!(common::extract_cookie(resp, "drive-refresh").is_none());
    let parsed = reqwest::Url::parse(location).expect("redirect location should parse");
    parsed
        .query_pairs()
        .find(|(key, _)| key == "pending")
        .map(|(_, value)| value.into_owned())
        .expect("email required redirect should include pending sign-in id")
}

pub async fn start_oidc_email_verification<S, B, E>(
    app: &S,
    flow_token: &str,
    email: &str,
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
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/external-auth/email-verification/start")
        .insert_header(("Cookie", external_auth_binding_cookie_header(flow_token)))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({
            "pending": flow_token,
            "email": email
        }))
        .to_request();
    test::call_service(app, req).await
}

pub async fn assert_start_oidc_email_verification_ok<S, B, E>(
    app: &S,
    flow_token: &str,
    email: &str,
) where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let resp = start_oidc_email_verification(app, flow_token, email).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["message"],
        "external auth email verification email sent"
    );
}

pub async fn confirm_oidc_email_verification<S, B, E>(app: &S, token: &str) -> ServiceResponse<B>
where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let (pending, cookie) = super::recovery_pending_cookie(token);
    assert!(
        !pending.is_empty(),
        "confirmation helper needs the mailed pending sign-in for token {token}"
    );
    assert!(
        !cookie.is_empty(),
        "confirmation helper needs the binding cookie for pending {pending}"
    );
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/external-auth/email-verification/confirm")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .insert_header(("Cookie", cookie))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({
            "pending": pending,
            "token": token,
        }))
        .to_request();
    test::call_service(app, req).await
}

pub async fn latest_oidc_email_verification_token(
    state: &aster_drive::runtime::PrimaryAppState,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
) -> String {
    common::flush_mail_outbox(state).await;
    let message = mailbox
        .last_message()
        .expect("OIDC email verification email should be sent");
    let content = if message.text_body.contains("#token=") {
        &message.text_body
    } else {
        &message.html_body
    };
    let token = common::extract_token_from_mail_message(&message, "#token=")
        .expect("OIDC verification mail should carry the Forge link token");
    let pending = content
        .find("pending=")
        .map(|at| {
            let rest = &content[at + "pending=".len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(rest.len());
            rest[..end].to_string()
        })
        .unwrap_or_default();
    let cookie = if pending.is_empty() {
        String::new()
    } else {
        external_auth_binding_cookie_header(&pending).to_string()
    };
    super::remember_recovery_cookie(&token, (pending, cookie));
    token
}

pub async fn disable_user(state: &aster_drive::runtime::PrimaryAppState, user_id: i64) {
    aster_drive::services::user::account::update(
        state,
        aster_drive::services::user::account::UpdateUserInput {
            id: user_id,
            email_verified: None,
            role: None,
            status: Some(aster_drive_model::types::UserStatus::Disabled),
            must_change_password: None,
            storage_quota: None,
            policy_group_id: None,
        },
    )
    .await
    .expect("user should disable");
}
