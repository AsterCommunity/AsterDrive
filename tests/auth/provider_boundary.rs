//! Drive owns identity/session policy; Forge owns provider endpoints and wire normalization.
//! Test doubles return the normalized provider boundary, never reimplement vendor protocols.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};
use actix_web::{body::MessageBody, dev::ServiceResponse, test};
use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::{
    entities::{external_auth_provider, forge_external_auth_identities},
    types::external_auth_provider::ExternalAuthCallbackMode,
};
use aster_forge_db::ExecuteSql as _;
use aster_forge_external_auth::flow::{
    EmailVerification, ExternalAuthAuthorizationStart, ExternalAuthCallback, ExternalAuthProfile,
};
use aster_forge_external_auth::provider::{
    ExternalAuthProviderConfig, ExternalAuthProviderDescriptor, ExternalAuthProviderDriver,
    ExternalAuthProviderKind as Kind, ExternalAuthProviderRegistry, ExternalAuthProviderTestResult,
    default_registry,
};
use aster_forge_external_auth::{ExternalAuthError, Result};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone)]
struct ProfileDriver {
    kind: Kind,
    reply: Arc<Mutex<std::result::Result<ExternalAuthProfile, &'static str>>>,
    exchanges: Arc<AtomicUsize>,
    probes: Arc<AtomicUsize>,
}

impl ProfileDriver {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            reply: Arc::new(Mutex::new(Ok({
                let mut profile = ExternalAuthProfile::new(
                    format!("provider://{}", kind.as_str()),
                    "stable-subject".into(),
                );
                profile.email = Some("provider-user@example.com".into());
                profile.email_verification = EmailVerification::Verified;
                profile.display_name = Some("Provider User".into());
                profile.preferred_username = Some("provider-user".into());
                profile
            }))),
            exchanges: Arc::new(AtomicUsize::new(0)),
            probes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn registry(&self) -> ExternalAuthProviderRegistry {
        let mut registry = ExternalAuthProviderRegistry::default();
        registry.register(self.clone()).unwrap();
        registry
    }

    fn profile(&self, change: impl FnOnce(&mut ExternalAuthProfile)) {
        change(self.reply.lock().unwrap().as_mut().unwrap());
    }
}

#[async_trait::async_trait]
impl ExternalAuthProviderDriver for ProfileDriver {
    fn kind(&self) -> Kind {
        self.kind
    }

    fn descriptor(&self) -> ExternalAuthProviderDescriptor {
        default_registry().descriptor_for(self.kind).unwrap()
    }

    async fn start_authorization(
        &self,
        provider: &ExternalAuthProviderConfig,
        redirect_uri: &str,
    ) -> Result<ExternalAuthAuthorizationStart> {
        assert_eq!(provider.provider_kind, self.kind);
        let state = uuid::Uuid::new_v4().to_string();
        let mut url = reqwest::Url::parse("https://provider.invalid/authorize").unwrap();
        url.query_pairs_mut()
            .append_pair("state", &state)
            .append_pair("redirect_uri", redirect_uri);
        Ok(ExternalAuthAuthorizationStart {
            authorization_url: url.into(),
            state,
            nonce: Some("boundary-nonce".into()),
            pkce_verifier: Some("boundary-pkce".into()),
        })
    }

    async fn exchange_callback(
        &self,
        provider: &ExternalAuthProviderConfig,
        callback: ExternalAuthCallback,
    ) -> Result<ExternalAuthProfile> {
        assert_eq!(provider.provider_kind, self.kind);
        assert_eq!(callback.code, "mock-code");
        assert_eq!(callback.nonce.as_deref(), Some("boundary-nonce"));
        assert_eq!(callback.pkce_verifier.as_deref(), Some("boundary-pkce"));
        assert_eq!(
            callback.redirect_uri,
            "http://localhost:8080/api/v1/auth/external-auth/callback"
        );
        self.exchanges.fetch_add(1, Ordering::SeqCst);
        self.reply.lock().unwrap().clone().map_err(|_| {
            ExternalAuthError::Provider(aster_forge_external_auth::ProviderFailure::new(
                aster_forge_external_auth::ProviderStep::TokenExchange,
                aster_forge_external_auth::ProviderProblem::Refused { error_code: None },
            ))
        })
    }

    async fn test_provider(
        &self,
        provider: &ExternalAuthProviderConfig,
    ) -> Result<ExternalAuthProviderTestResult> {
        assert_eq!(provider.provider_kind, self.kind);
        self.probes.fetch_add(1, Ordering::SeqCst);
        Ok(ExternalAuthProviderTestResult {
            provider: self.descriptor().display_name.into(),
            issuer: Some("provider://test".into()),
            authorization_endpoint: None,
            token_endpoint: None,
            userinfo_endpoint: None,
            jwks_key_count: None,
            checks: vec![],
        })
    }
}

async fn provider(state: &PrimaryAppState, kind: Kind, key: &str) -> external_auth_provider::Model {
    let mut model =
        external_auth::oauth2::external_auth_provider_model(key, "https://unused.invalid", true);
    model.provider_kind = Set(kind);
    model.protocol = Set(default_registry().descriptor_for(kind).unwrap().protocol);
    model.issuer_url = Set(None);
    model.authorization_url = Set(None);
    model.token_url = Set(None);
    model.userinfo_url = Set(None);
    model.callback_mode = Set(ExternalAuthCallbackMode::Unified);
    model.auto_provision_enabled = Set(true);
    external_auth::oauth2::insert_external_auth_provider(
        state,
        model,
        Some(external_auth::oauth2::TEST_CLIENT_SECRET),
    )
    .await
}

async fn begin<S, B, E>(app: &S, kind: Kind, key: &str) -> String
where
    S: actix_web::dev::Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/{}/{key}/start",
            kind.as_str()
        ))
        .insert_header(("Origin", "http://localhost:8080"))
        .set_json(serde_json::json!({"return_path":"/files"}))
        .to_request();
    let resp = test::call_service(app, req).await;
    if resp.status() != 200 {
        let status = resp.status();
        let body = test::read_body(resp).await;
        panic!(
            "external start failed {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let binding = external_auth::external_auth_binding_cookie_from_response(&resp);
    let body: Value = test::read_body_json(resp).await;
    let url = reqwest::Url::parse(body["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    external_auth::remember_external_auth_binding(&state, binding);
    state
}

#[actix_web::test]
async fn builtins_ignore_persisted_endpoint_overrides_without_fetching_them() {
    for (kind, expected) in [
        (Kind::GitHub, "https://github.com/login/oauth/authorize"),
        (Kind::Qq, "https://graph.qq.com/oauth2.0/authorize"),
    ] {
        let state = common::setup().await;
        external_auth::oauth2::configure_oauth2_public_site_url(&state);
        let mut stored = external_auth::oauth2::external_auth_provider_model(
            "fixed",
            "http://127.0.0.1:1",
            true,
        );
        stored.provider_kind = Set(kind);
        let _stored = external_auth::oauth2::insert_external_auth_provider(
            &state,
            stored,
            Some(external_auth::oauth2::TEST_CLIENT_SECRET),
        )
        .await;
        // No injected driver: exercise Forge's production endpoint policy.
        let app = create_test_app!(state);
        let req = test::TestRequest::post()
            .uri(&format!(
                "/api/v1/auth/external-auth/{}/fixed/start",
                kind.as_str()
            ))
            .insert_header(("Origin", "http://localhost:8080"))
            .set_json(serde_json::json!({}))
            .to_request();
        let resp = test::call_service(&app, req).await;
        if resp.status() != 200 {
            let status = resp.status();
            let body = test::read_body(resp).await;
            panic!(
                "builtin start failed {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let body: Value = test::read_body_json(resp).await;
        let url = reqwest::Url::parse(body["data"]["authorization_url"].as_str().unwrap()).unwrap();
        assert_eq!(
            format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap(),
                url.path()
            ),
            expected
        );
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "state" && !value.is_empty())
        );
        assert!(
            url.query_pairs()
                .any(|(key, value)| key == "code_challenge" && !value.is_empty())
        );
    }
}

#[actix_web::test]
async fn normalized_profiles_provision_identity_and_reject_state_replay() {
    for kind in [Kind::GitHub, Kind::Google] {
        let state = common::setup().await;
        external_auth::oauth2::configure_oauth2_public_site_url(&state);
        let driver = ProfileDriver::new(kind);
        let app = create_test_app!(state.clone(), driver.registry());
        let _ = register_and_login!(app);
        provider(&state, kind, "profile").await;
        let flow = begin(&app, kind, "profile").await;
        let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
        assert!(common::extract_cookie(&resp, "drive-access").is_some());
        let rows = forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].identity_namespace,
            format!("provider://{}", kind.as_str())
        );
        assert_eq!(rows[0].subject, "stable-subject");
        assert_eq!(
            rows[0].email_snapshot.as_deref(),
            Some("provider-user@example.com")
        );
        let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
        external_auth::oauth2::assert_oauth2_error_redirect(&resp);
        assert_eq!(driver.exchanges.load(Ordering::SeqCst), 1);
    }
}

#[actix_web::test]
async fn new_identity_enforces_missing_and_unverified_email_policy() {
    for kind in [Kind::GitHub, Kind::Google] {
        for (email, verified) in [(None, false), (Some("unverified@example.com"), false)] {
            let state = common::setup().await;
            common::configure_test_mail_delivery(&state);
            external_auth::oauth2::configure_oauth2_public_site_url(&state);
            let driver = ProfileDriver::new(kind);
            driver.profile(|profile| {
                profile.email = email.map(str::to_owned);
                profile.email_verification = if verified {
                    EmailVerification::Verified
                } else {
                    EmailVerification::Unverified
                };
            });
            let app = create_test_app!(state.clone(), driver.registry());
            provider(&state, kind, "unverified").await;
            let flow = begin(&app, kind, "unverified").await;
            let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
            // Forge sends every new identity without a verified address through the email step.
            assert!(
                !external_auth::oauth2::oauth2_email_required_flow(&resp).is_empty(),
                "{kind:?} {email:?} {verified} should require local email verification"
            );
            assert!(
                forge_external_auth_identities::Entity::find()
                    .all(state.writer_db())
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[actix_web::test]
async fn unverified_identity_without_mail_is_rejected_before_the_mail_step() {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::GitHub);
    driver.profile(|profile| {
        profile.email = Some("unverified@example.com".into());
        profile.email_verification = EmailVerification::Unverified;
    });
    let app = create_test_app!(state.clone(), driver.registry());
    provider(&state, Kind::GitHub, "no-mail").await;
    let flow = begin(&app, Kind::GitHub, "no-mail").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    external_auth::oauth2::assert_oauth2_error_redirect(&resp);
    assert!(
        forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        0
    );
}

#[actix_web::test]
async fn mail_step_refuses_mail_unavailable_after_callback() {
    let state = common::setup().await;
    common::configure_test_mail_delivery(&state);
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::GitHub);
    driver.profile(|profile| {
        profile.email = Some("mail-step@example.com".into());
        profile.email_verification = EmailVerification::Unverified;
    });
    let app = create_test_app!(state.clone(), driver.registry());
    provider(&state, Kind::GitHub, "mail-step").await;
    let flow = begin(&app, Kind::GitHub, "mail-step").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    let pending = external_auth::oauth2::oauth2_email_required_flow(&resp);

    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::mail::MAIL_SMTP_HOST_KEY,
        "",
    ));
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/external-auth/email-verification/start")
        .insert_header((
            "Cookie",
            external_auth::external_auth_binding_cookie_header(&pending),
        ))
        .insert_header(("Origin", "http://localhost:8080"))
        .set_json(serde_json::json!({
            "pending": pending,
            "email": "mail-step@example.com",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 503);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "mail.not_configured");
    assert_eq!(body["msg"], "mail delivery is not configured");
}

#[actix_web::test]
async fn existing_identity_survives_missing_provider_email() {
    for kind in [Kind::GitHub, Kind::Qq] {
        let state = common::setup().await;
        external_auth::oauth2::configure_oauth2_public_site_url(&state);
        let driver = ProfileDriver::new(kind);
        driver.profile(|profile| {
            profile.email = None;
            profile.email_verification = EmailVerification::Unverified;
        });
        let app = create_test_app!(state.clone(), driver.registry());
        let (admin, _) = register_and_login!(app);
        let user_id = admin_create_user!(app, admin, "linked", "linked@example.com", "password123");
        let stored = provider(&state, kind, "existing").await;
        external_auth::insert_forge_identity(
            state.writer_db(),
            user_id,
            stored.id,
            &format!("provider://{}", kind.as_str()),
            "stable-subject",
            Some("linked@example.com"),
            None,
        )
        .await;
        let flow = begin(&app, kind, "existing").await;
        let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
        assert!(common::extract_cookie(&resp, "drive-access").is_some());
        assert_eq!(
            forge_external_auth_identities::Entity::find()
                .all(state.writer_db())
                .await
                .unwrap()
                .len(),
            1
        );
    }
}

#[actix_web::test]
async fn qq_profile_without_email_requires_local_verification() {
    let state = common::setup().await;
    common::configure_test_mail_delivery(&state);
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Qq);
    driver.profile(|profile| {
        profile.email = None;
        profile.email_verification = EmailVerification::Unverified;
    });
    let app = create_test_app!(state.clone(), driver.registry());
    provider(&state, Kind::Qq, "qq").await;
    let flow = begin(&app, Kind::Qq, "qq").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert!(!external_auth::oauth2::oauth2_email_required_flow(&resp).is_empty());
    assert!(
        forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .unwrap()
            .is_empty()
    );
}

#[actix_web::test]
async fn provider_exchange_errors_issue_no_session_and_create_no_identity() {
    for kind in [Kind::GitHub, Kind::Google, Kind::Qq] {
        let state = common::setup().await;
        external_auth::oauth2::configure_oauth2_public_site_url(&state);
        let driver = ProfileDriver::new(kind);
        *driver.reply.lock().unwrap() = Err("provider rejected the callback");
        let app = create_test_app!(state.clone(), driver.registry());
        provider(&state, kind, "error").await;
        let flow = begin(&app, kind, "error").await;
        let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
        external_auth::oauth2::assert_oauth2_error_redirect(&resp);
        assert_eq!(driver.exchanges.load(Ordering::SeqCst), 1);
        assert!(
            forge_external_auth_identities::Entity::find()
                .all(state.writer_db())
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[actix_web::test]
async fn google_subject_stays_stable_across_email_changes() {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    let _ = register_and_login!(app);
    provider(&state, Kind::Google, "google").await;
    let flow = begin(&app, Kind::Google, "google").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    let original = forge_external_auth_identities::Entity::find()
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    driver.profile(|profile| profile.email = Some("changed@example.com".into()));
    let flow = begin(&app, Kind::Google, "google").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert!(
        common::extract_cookie(&resp, "drive-access").is_some(),
        "second callback status={} location={:?}",
        resp.status(),
        resp.headers().get("Location")
    );
    let rows = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, original.id);
    assert_eq!(rows[0].account_id, original.account_id);
    assert_eq!(
        rows[0].email_snapshot.as_deref(),
        Some("changed@example.com")
    );
    assert!(
        aster_drive::db::repository::user_repo::find_by_id(
            state.writer_db(),
            state.account_store(),
            original.account_id
        )
        .await
        .is_ok()
    );
}

#[actix_web::test]
async fn connection_tests_use_the_same_instance_registry_as_login() {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    let (admin, _) = register_and_login!(app);
    let stored = provider(&state, Kind::Google, "probe").await;
    for uri in [
        "/api/v1/admin/external-auth/providers/test".to_string(),
        format!("/api/v1/admin/external-auth/providers/{}/test", stored.id),
    ] {
        let req = test::TestRequest::post().uri(&uri)
            .insert_header(("Cookie", common::access_cookie_header(&admin)))
            .insert_header(common::csrf_header_for(&admin))
            .set_json(serde_json::json!({"provider_kind":"google", "client_id":"client", "client_secret":"secret"})).to_request();
        let resp = test::call_service(&app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(status, 200, "{uri}: {body}");
    }
    assert_eq!(driver.probes.load(Ordering::SeqCst), 2);
    let req = test::TestRequest::post().uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({"provider_kind":"google", "issuer_url":"http://127.0.0.1:1", "client_id":"client"})).to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    assert_eq!(driver.probes.load(Ordering::SeqCst), 2);
}

#[actix_web::test]
async fn registries_are_isolated_between_app_instances() {
    let first = ProfileDriver::new(Kind::Google);
    let second = ProfileDriver::new(Kind::Google);
    let first_app = create_test_app!(common::setup().await, first.registry());
    let second_app = create_test_app!(common::setup().await, second.registry());
    let (first_admin, _) = register_and_login!(first_app);
    let (second_admin, _) = register_and_login!(second_app);
    let first_req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&first_admin)))
        .insert_header(common::csrf_header_for(&first_admin))
        .set_json(serde_json::json!({"provider_kind":"google", "client_id":"client"}))
        .to_request();
    assert_eq!(
        test::call_service(&first_app, first_req).await.status(),
        200
    );
    assert_eq!(first.probes.load(Ordering::SeqCst), 1);
    assert_eq!(second.probes.load(Ordering::SeqCst), 0);
    let second_req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&second_admin)))
        .insert_header(common::csrf_header_for(&second_admin))
        .set_json(serde_json::json!({"provider_kind":"google", "client_id":"client"}))
        .to_request();
    assert_eq!(
        test::call_service(&second_app, second_req).await.status(),
        200
    );
    assert_eq!(first.probes.load(Ordering::SeqCst), 1);
    assert_eq!(second.probes.load(Ordering::SeqCst), 1);
}

#[actix_web::test]
async fn external_provisioning_requires_ready_setup() {
    // NeedsAdmin: the provider callback refuses to create the first account.
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    provider(&state, Kind::Google, "early-admin").await;
    let flow = begin(&app, Kind::Google, "early-admin").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("callback should redirect");
    assert!(
        location.contains("code=validation.system_not_initialized"),
        "NeedsAdmin should refuse provisioning: {location}"
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        0
    );
    assert!(
        forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .expect("identities should query")
            .is_empty()
    );

    // NeedsStorage: the administrator exists but provisioning still waits for storage setup.
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    state
        .writer_db()
        .execute_sql("UPDATE storage_policy_groups SET is_default = FALSE;")
        .await
        .expect("default storage group should clear");
    aster_drive::services::auth::local::setup(&state, "admin", "admin@example.com", "password123")
        .await
        .expect("administrator setup");
    assert_eq!(
        aster_drive::services::system_setup::state(state.writer_db())
            .await
            .unwrap(),
        aster_drive::services::system_setup::SystemSetupState::NeedsStorage
    );
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    provider(&state, Kind::Google, "early-storage").await;
    let flow = begin(&app, Kind::Google, "early-storage").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("callback should redirect");
    assert!(
        location.contains("code=validation.system_not_initialized"),
        "NeedsStorage should refuse provisioning: {location}"
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        1,
        "only the administrator account should exist"
    );
    assert!(
        forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .expect("identities should query")
            .is_empty()
    );
}

#[actix_web::test]
async fn authoritative_domains_make_provider_created_account_proven() {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    let _ = register_and_login!(app);
    let stored = provider(&state, Kind::Google, "authoritative").await;
    let mut active = stored.into_active_model();
    active.authoritative_domains = Set(Some(r#"["example.com"]"#.to_string()));
    active
        .update(state.writer_db())
        .await
        .expect("authoritative domains should update");
    let flow = begin(&app, Kind::Google, "authoritative").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    let identity = forge_external_auth_identities::Entity::find()
        .one(state.writer_db())
        .await
        .expect("identity should query")
        .expect("identity should exist");
    let account = state
        .account_store()
        .find_in(
            state.writer_db(),
            aster_forge_auth::AccountId::new(identity.account_id),
        )
        .await
        .expect("account should query")
        .expect("account should exist");
    assert!(
        matches!(
            account.standing(),
            aster_forge_auth::accounts::EmailStanding::Proven { .. }
        ),
        "an authoritative domain should mark the created address proven: {:?}",
        account.standing()
    );
}

#[actix_web::test]
async fn invalid_stored_trusted_tenant_is_ignored_at_runtime() {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    let driver = ProfileDriver::new(Kind::Google);
    let app = create_test_app!(state.clone(), driver.registry());
    let _ = register_and_login!(app);
    let stored = provider(&state, Kind::Google, "stale-tenant").await;
    let mut active = stored.into_active_model();
    active.trusted_tenant = Set(Some("11111111-2222-3333-4444-555555555555".to_string()));
    active
        .update(state.writer_db())
        .await
        .expect("stale tenant fixture should update");
    let flow = begin(&app, Kind::Google, "stale-tenant").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &flow).await;
    assert!(
        common::extract_cookie(&resp, "drive-access").is_some(),
        "a stale trusted tenant should be treated as none, not fail sign-in: status={} location={:?}",
        resp.status(),
        resp.headers().get("Location")
    );
}
