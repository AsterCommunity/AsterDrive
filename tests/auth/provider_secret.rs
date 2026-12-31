//! External-auth provider client secrets: sealed at rest, redacted in the admin API, opened
//! only for runtime driver configuration; deletion rechecks the live administrator role.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::db::repository::external_auth_provider_repo;
use aster_drive::services::auth::external;
use aster_drive_model::entities::external_auth_provider;
use aster_drive_model::types::AuditAction;
use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{AuditLogFilter, AuditLogOrder, AuditLogQuery};
use aster_forge_auth::sessions::SessionProof;
use aster_forge_crypto::MasterKey;
use sea_orm::{ActiveValue::Set, IntoActiveModel};
use serde_json::Value;

use crate::external_auth::oauth2::{
    TEST_CLIENT_SECRET, external_auth_provider_model, insert_external_auth_provider,
};
use crate::external_auth::oidc::{
    TestOidcProviderOptions, configure_oidc_public_site_url,
    create_external_auth_provider_with_key, finish_oidc_callback, oidc_email_required_flow,
    start_mock_external_auth_provider, start_oidc_login,
};
use crate::{common, external_auth};

fn test_master_key() -> MasterKey {
    MasterKey::new(common::TEST_MFA_SECRET_KEY.to_owned()).expect("test master key")
}

fn other_master_key() -> MasterKey {
    MasterKey::new("other-provider-secret-master-key-for-tests".to_owned())
        .expect("other master key")
}

async fn session_proof(
    state: &aster_drive::runtime::PrimaryAppState,
    access: &str,
) -> SessionProof {
    let live = state
        .account_kernel()
        .sessions()
        .live(access)
        .await
        .expect("session lookup should succeed")
        .expect("session should be live");
    SessionProof::new(&live).expect("unrestricted session")
}

async fn admin_state() -> aster_drive::runtime::PrimaryAppState {
    let state = common::setup().await;
    external_auth::oauth2::configure_oauth2_public_site_url(&state);
    state
}

async fn audit_entries_for(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    action: AuditAction,
) -> usize {
    aster_drive::services::ops::audit::flush(state)
        .await
        .expect("audit flush should succeed");
    state
        .audit_store()
        .find_with_filters_cursor(AuditLogQuery {
            filter: AuditLogFilter {
                action: Some(action.as_str()),
                ..AuditLogFilter::default()
            },
            order: AuditLogOrder {
                key: aster_forge_audit::AuditLogSortKey::Id,
                direction: SortOrder::Desc,
            },
            limit: PageLimit::new(10, aster_forge_audit::PAGE_LIMIT_MAX),
            cursor: None,
        })
        .await
        .expect("audit query should succeed")
        .items
        .len()
}

#[actix_web::test]
async fn provider_client_secret_is_sealed_and_admin_api_only_reports_redacted_status() {
    let state = admin_state().await;
    let app = create_test_app!(state.clone());
    let (admin, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "provider_kind": "generic_oauth2",
            "display_name": "Sealed OAuth2",
            "authorization_url": "https://idp.example.com/authorize",
            "token_url": "https://idp.example.com/token",
            "userinfo_url": "https://idp.example.com/userinfo",
            "client_id": "client-id",
            "client_secret": "first-plain-secret",
            "scopes": "read:user"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let created: Value = test::read_body_json(resp).await;
    assert_eq!(created["data"]["client_secret"], "***REDACTED***");
    assert_eq!(created["data"]["client_secret_configured"], true);
    let provider_id = created["data"]["id"].as_i64().expect("provider id");
    assert!(
        !created.to_string().contains("first-plain-secret"),
        "the plaintext secret never leaves the server"
    );

    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .expect("provider row should exist");
    let envelope = row
        .sealed_client_secret
        .clone()
        .expect("the secret should be stored sealed");
    assert_ne!(envelope, "first-plain-secret");
    assert!(!envelope.contains("first-plain-secret"));
    assert_eq!(
        aster_drive_migration::provider_secrets::open_client_secret(
            &test_master_key(),
            provider_id,
            &envelope
        )
        .expect("the envelope should open with the test master key"),
        "first-plain-secret"
    );
    let debug = format!("{row:?}");
    assert!(debug.contains(r#"sealed_client_secret: Some("***REDACTED***")"#));
    assert!(!debug.contains("first-plain-secret"));

    // Omitted secret keeps the stored envelope untouched.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "display_name": "Renamed" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap();
    assert_eq!(row.sealed_client_secret.as_deref(), Some(envelope.as_str()));

    // A redacted placeholder also keeps the stored envelope.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "client_secret": "***REDACTED***" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap();
    assert_eq!(row.sealed_client_secret.as_deref(), Some(envelope.as_str()));

    // A new secret is sealed anew for the same provider id.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "client_secret": "second-plain-secret" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["client_secret_configured"], true);
    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap();
    let replaced = row
        .sealed_client_secret
        .clone()
        .expect("secret should stay stored");
    assert_ne!(replaced, envelope);
    assert_eq!(
        aster_drive_migration::provider_secrets::open_client_secret(
            &test_master_key(),
            provider_id,
            &replaced
        )
        .unwrap(),
        "second-plain-secret"
    );

    // `null` clears the stored secret.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "client_secret": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["client_secret"], Value::Null);
    assert_eq!(body["data"]["client_secret_configured"], false);
    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap();
    assert_eq!(row.sealed_client_secret, None);

    // A provider created without a secret stores none.
    let created = external_auth::oauth2::create_oauth2_provider_with(
        &app,
        &admin,
        external_auth::oauth2::TestOAuth2ProviderOptions {
            client_secret: None,
            ..external_auth::oauth2::TestOAuth2ProviderOptions::mock("https://idp.example.com")
        },
    )
    .await;
    let none_id = created["data"]["id"].as_i64().expect("provider id");
    assert_eq!(created["data"]["client_secret"], Value::Null);
    assert_eq!(created["data"]["client_secret_configured"], false);
    assert_eq!(
        external_auth_provider_repo::find_by_id(state.writer_db(), none_id)
            .await
            .unwrap()
            .sealed_client_secret,
        None
    );
}

#[actix_web::test]
async fn runtime_refuses_a_sealed_secret_that_another_master_key_sealed() {
    let state = admin_state().await;
    let app = create_test_app!(state.clone());
    let (admin, _) = register_and_login!(app);
    let created = external_auth::oauth2::create_oauth2_provider_with(
        &app,
        &admin,
        external_auth::oauth2::TestOAuth2ProviderOptions::mock("https://idp.example.com"),
    )
    .await;
    let provider_id = created["data"]["id"].as_i64().expect("provider id");

    let row = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap();
    let wrong_envelope = aster_drive_migration::provider_secrets::seal_client_secret(
        &other_master_key(),
        provider_id,
        "wrong-key-secret",
    )
    .expect("wrong-key envelope should seal");
    let mut active: external_auth_provider::ActiveModel = row.into_active_model();
    active.sealed_client_secret = Set(Some(wrong_envelope.clone()));
    external_auth_provider_repo::update(state.writer_db(), active)
        .await
        .unwrap();

    let error = external::test_provider(
        &state,
        aster_forge_external_auth::provider::default_registry(),
        provider_id,
    )
    .await
    .expect_err("a secret sealed with another key must not open");
    let message = error.to_string();
    assert!(message.contains("auth.mfa_secret_key"), "{message}");
    assert!(message.contains(&format!("#{provider_id}")), "{message}");
    assert!(!message.contains("wrong-key-secret"), "{message}");
    assert!(!message.contains(&wrong_envelope), "{message}");

    // The admin view still reports the configured status without opening the envelope.
    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["client_secret_configured"], true);
    assert_eq!(body["data"]["client_secret"], "***REDACTED***");
}

#[actix_web::test]
async fn provider_deletion_rechecks_the_admin_role_after_locking_the_session() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (admin, _) = register_and_login!(app);
    let second_id = admin_create_user!(
        app,
        admin,
        "secondadmin",
        "secondadmin@example.com",
        "password123"
    );
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{second_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "role": "admin" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    let (second_access, _) = login_user!(app, "secondadmin", "password123");
    let proof = session_proof(&state, &second_access).await;

    let provider = insert_external_auth_provider(
        &state,
        external_auth_provider_model("keep", "https://unused.invalid", true),
        Some(TEST_CLIENT_SECRET),
    )
    .await;
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{second_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "role": "user" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);
    let profile = aster_drive::db::repository::account_profile_repo::find_by_id(
        state.writer_db(),
        proof.account().get(),
    )
    .await
    .expect("profile lookup")
    .expect("demoted profile should exist");
    assert_eq!(profile.id, second_id);
    assert!(
        !profile.role.is_admin(),
        "the second administrator should be demoted"
    );
    let stored = external_auth_provider_repo::find_by_id(state.writer_db(), provider.id)
        .await
        .expect("the provider should exist before the delete checks");
    assert!(
        aster_forge_external_auth::provider::default_registry().contains(stored.provider_kind),
        "provider kind should be supported: {:?}",
        stored.provider_kind
    );

    // The route guard sees the demoted role on the next request.
    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{}",
            provider.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&second_access)))
        .insert_header(common::csrf_header_for(&second_access))
        .to_request();
    let err = test::try_call_service(&app, req)
        .await
        .expect_err("the route guard must reject the demoted administrator");
    assert_eq!(err.error_response().status(), 403);

    // A request that already passed the route guard with the old snapshot makes the same decision.
    for target in [provider.id, i64::MAX] {
        let error = external::delete_provider(&state, &proof, target)
            .await
            .expect_err("a demoted administrator cannot delete providers");
        assert_eq!(
            error.http_status().as_u16(),
            403,
            "target {target}: {error:?} code={:?}",
            error.api_error_code()
        );
        assert_eq!(error.api_error_code(), ApiErrorCode::AuthAdminRequired);
    }
    assert_eq!(
        external_auth_provider_repo::find_by_id(state.writer_db(), provider.id)
            .await
            .expect("provider should remain")
            .key,
        provider.key
    );
    assert_eq!(
        audit_entries_for(&state, AuditAction::AdminDeleteExternalAuthProvider).await,
        0,
        "a refused deletion must not audit a removal"
    );
}

#[actix_web::test]
async fn a_revoked_session_cannot_delete_a_provider() {
    let state = common::setup().await;
    let app = create_test_app!(state.clone());
    let (admin, _) = register_and_login!(app);
    let provider = insert_external_auth_provider(
        &state,
        external_auth_provider_model("revoked", "https://unused.invalid", true),
        Some(TEST_CLIENT_SECRET),
    )
    .await;
    let proof = session_proof(&state, &admin).await;
    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/auth/sessions/{}",
            proof.session().as_str()
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let error = external::delete_provider(&state, &proof, provider.id)
        .await
        .expect_err("an ended session cannot delete a provider");
    assert_eq!(error.http_status().as_u16(), 401);
    assert_eq!(
        external_auth_provider_repo::find_by_id(state.writer_db(), provider.id)
            .await
            .expect("provider should remain")
            .key,
        provider.key
    );
}

#[actix_web::test]
async fn after_mail_confirmation_creates_at_first_sign_in_without_mail_delivery() {
    for missing in [
        aster_drive::config::mail::MAIL_SMTP_HOST_KEY,
        aster_drive::config::mail::MAIL_FROM_ADDRESS_KEY,
    ] {
        let (mock, server) = start_mock_external_auth_provider().await;
        let state = common::setup().await;
        configure_oidc_public_site_url(&state);
        common::configure_test_mail_delivery(&state);
        state
            .runtime_config
            .apply(common::system_config_model(missing, ""));
        let app = create_test_app!(state.clone());
        let (admin, _) = register_and_login!(app);
        let provider_key = create_external_auth_provider_with_key(
            &app,
            &admin,
            TestOidcProviderOptions::mock(&mock.issuer),
        )
        .await;

        let state_value = start_oidc_login(&app, &mock, &provider_key, "/files").await;
        let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
        assert_eq!(resp.status(), 302, "{missing}");
        assert!(
            common::extract_cookie(&resp, "drive-access").is_some(),
            "{missing}: a vouched address creates the account at the callback"
        );
        let location = resp
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(
            !location.contains("email_verification"),
            "{missing}: no mail step is entered: {location}"
        );
        aster_drive::db::repository::user_repo::find_by_email(
            state.writer_db(),
            state.account_store(),
            "oidc-user@example.com",
        )
        .await
        .expect("user lookup should succeed")
        .expect("the account should be created at first sign-in");
        server.stop(true).await;
    }
}

#[actix_web::test]
async fn mail_delivery_configures_after_mail_confirmation_for_a_vouched_address() {
    let (mock, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin,
        TestOidcProviderOptions::mock(&mock.issuer),
    )
    .await;

    let state_value = start_oidc_login(&app, &mock, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let _pending = oidc_email_required_flow(&resp);
    assert!(
        aster_drive::db::repository::user_repo::find_by_email(
            state.writer_db(),
            state.account_store(),
            "oidc-user@example.com",
        )
        .await
        .expect("user lookup should succeed")
        .is_none(),
        "with mail delivery configured the account waits for mail confirmation"
    );
    server.stop(true).await;
}

#[actix_web::test]
async fn without_mail_delivery_an_unvouched_address_is_refused() {
    for (case, email, verified) in [
        ("unverified", Some("unverified@example.com"), Some(false)),
        ("missing verification", Some("oidc-user@example.com"), None),
        ("no address", None, Some(true)),
    ] {
        let (mock, server) = start_mock_external_auth_provider().await;
        match email {
            Some(email) => mock.set_email(email),
            None => mock.clear_email(),
        }
        match verified {
            Some(verified) => mock.set_email_verified(verified),
            None => mock.clear_email_verified_claim(),
        }
        let state = common::setup().await;
        configure_oidc_public_site_url(&state);
        state.runtime_config.apply(common::system_config_model(
            aster_drive::config::mail::MAIL_SMTP_HOST_KEY,
            "",
        ));
        let app = create_test_app!(state.clone());
        let (admin, _) = register_and_login!(app);
        let provider_key = create_external_auth_provider_with_key(
            &app,
            &admin,
            TestOidcProviderOptions::mock(&mock.issuer),
        )
        .await;

        let state_value = start_oidc_login(&app, &mock, &provider_key, "/files").await;
        let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
        assert_eq!(resp.status(), 302, "{case}");
        let location = resp
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .expect("redirect location");
        assert_eq!(
            location, "http://localhost:8080/login?external_auth=error",
            "{case}: the callback refuses the sign-in without exposing a server error code"
        );
        assert!(
            common::extract_cookie(&resp, "drive-access").is_none(),
            "{case}"
        );
        if let Some(email) = email {
            assert!(
                aster_drive::db::repository::user_repo::find_by_email(
                    state.writer_db(),
                    state.account_store(),
                    email,
                )
                .await
                .expect("user lookup should succeed")
                .is_none(),
                "{case}: no account is created"
            );
        }
        server.stop(true).await;
    }
}
