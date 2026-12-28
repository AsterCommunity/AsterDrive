//! 集成测试：`oidc`。

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::config::auth_runtime;
use aster_drive::db::repository::{config_repo, external_auth_provider_repo};
use aster_drive::services::auth::local;
use aster_drive::services::auth::mfa::totp;
use aster_drive_model::entities::{external_auth_provider, forge_external_auth_identities};
use aster_drive_model::types::AuditAction;
use aster_forge_api::SortOrder;
use aster_forge_audit::{AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery};
use chrono::Utc;
use external_auth::oidc::*;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter,
};
use serde_json::Value;
use uuid::Uuid;

async fn latest_audit_entry(
    state: &impl aster_drive::runtime::SharedRuntimeState,
    action: AuditAction,
) -> AuditLogEntry {
    aster_drive::services::ops::audit::flush(state)
        .await
        .unwrap();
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
            limit: aster_forge_api::PageLimit::new(10, aster_forge_audit::PAGE_LIMIT_MAX),
            cursor: None,
        })
        .await
        .expect("audit query should succeed")
        .items
        .into_iter()
        .next()
        .expect("audit entry should exist")
}

#[actix_web::test]
async fn admin_provider_api_masks_secret_and_public_list_only_shows_enabled() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);

    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, false).await;
    let provider_key = created_provider_key(&created);
    assert!(Uuid::parse_str(&provider_key).is_ok());
    assert_eq!(created["data"]["client_secret"], "***REDACTED***");
    assert_eq!(created["data"]["client_secret_configured"], true);
    assert_eq!(created["data"]["callback_mode"], "legacy");
    assert_eq!(
        created["data"]["callback_uri"],
        format!("http://localhost:8080/api/v1/auth/external-auth/oidc/{provider_key}/callback")
    );
    assert_eq!(
        created["data"]["unified_callback_uri"],
        "http://localhost:8080/api/v1/auth/external-auth/callback"
    );
    assert_eq!(
        created["data"]["legacy_callback_uri"],
        format!("http://localhost:8080/api/v1/auth/external-auth/oidc/{provider_key}/callback")
    );
    assert_eq!(
        created["data"]["icon_url"],
        "/static/external-auth/mock.svg"
    );

    let req = test::TestRequest::get()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let list_body: Value = test::read_body_json(resp).await;
    assert_eq!(list_body["data"]["total"], 1);
    assert_eq!(
        list_body["data"]["items"][0]["client_secret"],
        "***REDACTED***"
    );

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/external-auth/providers")
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let public_body: Value = test::read_body_json(resp).await;
    assert_eq!(public_body["data"][0]["key"], provider_key);
    assert_eq!(
        public_body["data"][0]["icon_url"],
        "/static/external-auth/mock.svg"
    );
    assert!(public_body["data"][0].get("client_secret").is_none());

    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "enabled": false }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/external-auth/providers")
        .to_request();
    let resp = test::call_service(&app, req).await;
    let public_body: Value = test::read_body_json(resp).await;
    assert_eq!(public_body["data"].as_array().unwrap().len(), 0);

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_provider_creation_defaults_to_unified_callback_mode() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "display_name": "Unified default",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["callback_mode"], "unified");
    assert_eq!(
        body["data"]["callback_uri"],
        "http://localhost:8080/api/v1/auth/external-auth/callback"
    );
    server.stop(true).await;
}

#[actix_web::test]
async fn admin_cannot_remove_last_external_provider_when_local_methods_are_disabled() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);

    let first = create_external_auth_provider_with(
        &app,
        &admin_token,
        TestOidcProviderOptions::mock(&mock_provider.issuer),
    )
    .await;
    let second = create_external_auth_provider_with(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            display_name_prefix: "second".to_string(),
            ..TestOidcProviderOptions::mock(&mock_provider.issuer)
        },
    )
    .await;
    let first_id = first["data"]["id"].as_i64().unwrap();
    let second_id = second["data"]["id"].as_i64().unwrap();

    for key in [
        auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY,
    ] {
        config_repo::upsert(state.system_config(), key, "false", 1)
            .await
            .expect("login method config should update in the authoritative database");
    }
    let stale_policy = auth_runtime::RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    assert!(stale_policy.password_login_enabled);
    assert!(stale_policy.passkey_login_enabled);

    let patch_provider = |id: i64, enabled: bool| {
        test::TestRequest::patch()
            .uri(&format!("/api/v1/admin/external-auth/providers/{id}"))
            .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
            .insert_header(common::csrf_header_for(&admin_token))
            .set_json(serde_json::json!({ "enabled": enabled }))
            .to_request()
    };
    let resp = test::call_service(&app, patch_provider(first_id, false)).await;
    assert_eq!(resp.status(), 200);

    let resp = test::call_service(&app, patch_provider(second_id, false)).await;
    assert_eq!(
        resp.status(),
        403,
        "disabling the last enabled provider must be rejected"
    );

    let req = test::TestRequest::delete()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{second_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 403);

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/admin/external-auth/providers/{first_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_provider_kind_api_drives_create_contract() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::get()
        .uri("/api/v1/admin/external-auth/provider-kinds")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let kinds = body["data"]
        .as_array()
        .expect("provider kind list should be an array");
    assert_eq!(kinds.len(), 6);
    let oidc = kinds
        .iter()
        .find(|kind| kind["kind"] == "oidc")
        .expect("OIDC kind should be listed");
    assert_eq!(oidc["protocol"], "oidc");
    assert_eq!(oidc["create_defaults"]["display_name"], "");
    assert_eq!(oidc["create_defaults"]["options"], serde_json::json!({}));
    assert_eq!(oidc["create_defaults"]["require_email_verified"], true);
    assert_eq!(oidc["create_defaults"]["scopes"], "openid email profile");
    assert_eq!(oidc["create_defaults"]["enabled"], true);
    assert_eq!(oidc["create_defaults"]["auto_provision_enabled"], false);
    assert_eq!(
        oidc["create_defaults"]["auto_link_verified_email_enabled"],
        false
    );
    assert_eq!(oidc["default_scopes"], "openid email profile");
    assert_eq!(oidc["issuer_url_supported"], true);
    assert_eq!(oidc["supports_discovery"], true);
    assert_eq!(oidc["supports_pkce"], true);

    let generic_oauth2 = kinds
        .iter()
        .find(|kind| kind["kind"] == "generic_oauth2")
        .expect("Generic OAuth2 kind should be listed");
    assert_eq!(generic_oauth2["protocol"], "oauth2");
    assert_eq!(generic_oauth2["create_defaults"]["display_name"], "");
    assert_eq!(
        generic_oauth2["create_defaults"]["options"],
        serde_json::json!({})
    );
    assert_eq!(
        generic_oauth2["create_defaults"]["require_email_verified"],
        true
    );
    assert_eq!(generic_oauth2["issuer_url_supported"], true);
    assert_eq!(generic_oauth2["issuer_url_required"], false);
    assert_eq!(
        generic_oauth2["manual_endpoint_configuration_supported"],
        true
    );
    assert_eq!(generic_oauth2["authorization_url_required"], true);
    assert_eq!(generic_oauth2["token_url_required"], true);
    assert_eq!(generic_oauth2["userinfo_url_required"], true);
    assert_eq!(generic_oauth2["supports_discovery"], false);

    let github = kinds
        .iter()
        .find(|kind| kind["kind"] == "github")
        .expect("GitHub kind should be listed");
    assert_eq!(github["protocol"], "oauth2");
    assert_eq!(github["create_defaults"]["display_name"], "GitHub");
    assert_eq!(github["create_defaults"]["options"], serde_json::json!({}));
    assert_eq!(github["create_defaults"]["require_email_verified"], true);
    assert_eq!(github["issuer_url_supported"], false);
    assert_eq!(github["default_scopes"], "read:user user:email");
    assert_eq!(github["issuer_url_required"], false);
    assert_eq!(github["manual_endpoint_configuration_supported"], false);
    assert_eq!(github["authorization_url_required"], false);
    assert_eq!(github["token_url_required"], false);
    assert_eq!(github["userinfo_url_required"], false);
    assert_eq!(github["supports_discovery"], false);
    assert_eq!(github["supports_pkce"], true);
    assert_eq!(github["supports_email_verified_claim"], false);

    let google = kinds
        .iter()
        .find(|kind| kind["kind"] == "google")
        .expect("Google kind should be listed");
    assert_eq!(google["protocol"], "oidc");
    assert_eq!(google["create_defaults"]["display_name"], "Google");
    assert_eq!(google["create_defaults"]["options"], serde_json::json!({}));
    assert_eq!(google["create_defaults"]["require_email_verified"], true);
    assert_eq!(google["issuer_url_supported"], false);
    assert_eq!(google["default_scopes"], "openid profile email");
    assert_eq!(google["issuer_url_required"], false);
    assert_eq!(google["manual_endpoint_configuration_supported"], false);
    assert_eq!(google["authorization_url_required"], false);
    assert_eq!(google["token_url_required"], false);
    assert_eq!(google["userinfo_url_required"], false);
    assert_eq!(google["supports_discovery"], true);
    assert_eq!(google["supports_pkce"], true);
    assert_eq!(google["supports_email_verified_claim"], true);

    let microsoft = kinds
        .iter()
        .find(|kind| kind["kind"] == "microsoft")
        .expect("Microsoft kind should be listed");
    assert_eq!(microsoft["protocol"], "oidc");
    assert_eq!(
        microsoft["create_defaults"]["options"],
        serde_json::json!({ "microsoft": { "tenant": "common" } })
    );
    assert_eq!(microsoft["create_defaults"]["display_name"], "Microsoft");
    assert_eq!(
        microsoft["create_defaults"]["require_email_verified"],
        false
    );
    assert_eq!(microsoft["issuer_url_supported"], false);
    assert_eq!(microsoft["default_scopes"], "openid profile email");
    assert_eq!(microsoft["issuer_url_required"], false);
    assert_eq!(microsoft["manual_endpoint_configuration_supported"], false);
    assert_eq!(microsoft["authorization_url_required"], false);
    assert_eq!(microsoft["token_url_required"], false);
    assert_eq!(microsoft["userinfo_url_required"], false);
    assert_eq!(microsoft["supports_discovery"], true);
    assert_eq!(microsoft["supports_pkce"], true);
    assert_eq!(microsoft["supports_email_verified_claim"], false);

    let qq = kinds
        .iter()
        .find(|kind| kind["kind"] == "qq")
        .expect("QQ kind should be listed");
    assert_eq!(qq["protocol"], "oauth2");
    assert_eq!(qq["create_defaults"]["display_name"], "QQ");
    assert_eq!(qq["create_defaults"]["options"], serde_json::json!({}));
    assert_eq!(qq["create_defaults"]["require_email_verified"], false);
    assert_eq!(qq["issuer_url_supported"], false);
    assert_eq!(qq["default_scopes"], "get_user_info");
    assert_eq!(qq["issuer_url_required"], false);
    assert_eq!(qq["manual_endpoint_configuration_supported"], false);
    assert_eq!(qq["authorization_url_required"], false);
    assert_eq!(qq["token_url_required"], false);
    assert_eq!(qq["userinfo_url_required"], false);
    assert_eq!(qq["supports_discovery"], false);
    assert_eq!(qq["supports_pkce"], true);
    assert_eq!(qq["supports_email_verified_claim"], false);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "display_name": "Default Enabled",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let created: Value = test::read_body_json(resp).await;
    assert_eq!(created["data"]["provider_kind"], "oidc");
    assert_eq!(created["data"]["protocol"], "oidc");
    assert_eq!(created["data"]["enabled"], true);
    assert!(Uuid::parse_str(created["data"]["key"].as_str().unwrap()).is_ok());

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "display_name": "Missing Kind",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_update_external_auth_provider_rejects_identity_fields() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, false).await;
    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");

    for payload in [
        serde_json::json!({
            "display_name": "Changed Provider Kind",
            "provider_kind": "github",
        }),
        serde_json::json!({
            "display_name": "Changed Key",
            "key": "github",
        }),
    ] {
        let req = test::TestRequest::patch()
            .uri(&format!(
                "/api/v1/admin/external-auth/providers/{provider_id}"
            ))
            .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
            .insert_header(common::csrf_header_for(&admin_token))
            .set_json(payload)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400);
    }

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let provider: Value = test::read_body_json(resp).await;
    assert_eq!(provider["data"]["provider_kind"], "oidc");
    assert_eq!(provider["data"]["key"], created["data"]["key"]);
    assert_eq!(
        provider["data"]["display_name"],
        created["data"]["display_name"]
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_google_provider_uses_fixed_defaults_and_rejects_test_issuer_override() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "google",
            "display_name": "Google",
            "authorization_url": "https://accounts.google.com/o/oauth2/v2/auth",
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "google",
            "display_name": "Google",
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["provider_kind"], "google");
    assert_eq!(body["data"]["protocol"], "oidc");
    assert_eq!(body["data"]["issuer_url"], Value::Null);
    assert_eq!(body["data"]["options"], serde_json::json!({}));
    assert_eq!(body["data"]["authorization_url"], Value::Null);
    assert_eq!(body["data"]["token_url"], Value::Null);
    assert_eq!(body["data"]["userinfo_url"], Value::Null);
    assert_eq!(body["data"]["scopes"], "openid profile email");

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "google",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert!(body["msg"].as_str().unwrap().contains("issuer_url"));

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_create_and_test_microsoft_provider_uses_oidc_defaults() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "microsoft",
            "display_name": "Microsoft",
            "options": { "microsoft": { "tenant": "organizations" } },
            "authorization_url": "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "microsoft",
            "display_name": "Microsoft",
            "options": { "microsoft": { "tenant": "organizations" } },
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["provider_kind"], "microsoft");
    assert_eq!(body["data"]["protocol"], "oidc");
    assert_eq!(body["data"]["issuer_url"], Value::Null);
    assert_eq!(
        body["data"]["options"]["microsoft"]["tenant"],
        "organizations"
    );
    assert_eq!(body["data"]["authorization_url"], Value::Null);
    assert_eq!(body["data"]["token_url"], Value::Null);
    assert_eq!(body["data"]["userinfo_url"], Value::Null);
    assert_eq!(body["data"]["scopes"], "openid profile email");
    assert_eq!(body["data"]["require_email_verified"], false);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "microsoft",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["provider"], "Microsoft");
    assert_eq!(body["data"]["issuer"], mock_provider.issuer);
    assert_eq!(
        body["data"]["authorization_endpoint"],
        format!("{}/authorize", mock_provider.issuer)
    );
    assert_eq!(
        body["data"]["token_endpoint"],
        format!("{}/token", mock_provider.issuer)
    );
    assert_eq!(body["data"]["jwks_key_count"], 1);
    assert_eq!(body["data"]["checks"][0]["name"], "discovery");
    assert_eq!(body["data"]["checks"][1]["name"], "jwks");

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_specialized_providers_reject_configurable_connection_urls() {
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let url_fields = [
        ("issuer_url", "https://idp.example.com"),
        ("authorization_url", "https://idp.example.com/authorize"),
        ("token_url", "https://idp.example.com/token"),
        ("userinfo_url", "https://idp.example.com/userinfo"),
    ];

    for provider_kind in ["github", "google", "microsoft", "qq"] {
        for (field, value) in url_fields {
            let mut payload = serde_json::json!({
                "provider_kind": provider_kind,
                "display_name": provider_kind,
                "client_id": TEST_CLIENT_ID,
                "client_secret": "super-secret",
            });
            payload
                .as_object_mut()
                .unwrap()
                .insert(field.to_string(), Value::String(value.to_string()));
            let req = test::TestRequest::post()
                .uri("/api/v1/admin/external-auth/providers")
                .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
                .insert_header(common::csrf_header_for(&admin_token))
                .set_json(payload)
                .to_request();
            let resp = test::call_service(&app, req).await;
            let status = resp.status();
            let body: Value = test::read_body_json(resp).await;
            assert_eq!(status, 400, "{provider_kind} create {field}: {body:#?}");
            assert!(
                body["msg"].as_str().unwrap().contains(field),
                "{provider_kind} create {field}: {body:#?}"
            );
        }
    }

    for provider_kind in ["github", "google", "microsoft", "qq"] {
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/external-auth/providers")
            .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
            .insert_header(common::csrf_header_for(&admin_token))
            .set_json(serde_json::json!({
                "provider_kind": provider_kind,
                "display_name": provider_kind,
                "client_id": TEST_CLIENT_ID,
                "client_secret": "super-secret",
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201, "{provider_kind}");
        let body: Value = test::read_body_json(resp).await;
        let provider_id = body["data"]["id"].as_i64().unwrap();

        for (field, value) in url_fields {
            let mut payload = serde_json::Map::new();
            payload.insert(field.to_string(), Value::String(value.to_string()));
            let req = test::TestRequest::patch()
                .uri(&format!(
                    "/api/v1/admin/external-auth/providers/{provider_id}"
                ))
                .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
                .insert_header(common::csrf_header_for(&admin_token))
                .set_json(Value::Object(payload))
                .to_request();
            let resp = test::call_service(&app, req).await;
            let status = resp.status();
            let body: Value = test::read_body_json(resp).await;
            assert_eq!(status, 400, "{provider_kind} update {field}: {body:#?}");
            assert!(
                body["msg"].as_str().unwrap().contains(field),
                "{provider_kind} update {field}: {body:#?}"
            );
        }
    }
}

#[actix_web::test]
async fn admin_microsoft_provider_rejects_issuer_url_configuration() {
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    for issuer_url in [
        "organizations",
        "https://login.microsoftonline.com/organizations/v2.0",
    ] {
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/external-auth/providers")
            .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
            .insert_header(common::csrf_header_for(&admin_token))
            .set_json(serde_json::json!({
                "provider_kind": "microsoft",
                "display_name": "Microsoft",
                "issuer_url": issuer_url,
                "client_id": TEST_CLIENT_ID,
                "client_secret": "super-secret",
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        let status = resp.status();
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(status, 400, "{body:#?}");
        assert!(body["msg"].as_str().unwrap().contains("issuer_url"));
    }

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "microsoft",
            "display_name": "Microsoft",
            "options": { "microsoft": { "tenant": "organizations" } },
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    let provider_id = body["data"]["id"].as_i64().unwrap();

    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "issuer_url": "consumers",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    let status = resp.status();
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(status, 400, "{body:#?}");
    assert!(body["msg"].as_str().unwrap().contains("issuer_url"));
}

#[actix_web::test]
async fn admin_microsoft_legacy_issuer_preserves_unparseable_values() {
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);

    let valid_legacy = microsoft_external_auth_provider_model(
        "microsoft-legacy-valid",
        "https://login.microsoftonline.com/Organizations/v2.0/",
        true,
    )
    .insert(state.writer_db())
    .await
    .expect("valid legacy Microsoft provider should insert");
    let invalid_legacy = microsoft_external_auth_provider_model(
        "microsoft-legacy-invalid",
        "https://idp.example.com/organizations/v2.0",
        true,
    )
    .insert(state.writer_db())
    .await
    .expect("invalid legacy Microsoft provider should insert");

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{}",
            valid_legacy.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["issuer_url"], Value::Null);
    assert_eq!(
        body["data"]["options"]["microsoft"]["tenant"],
        "organizations"
    );

    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{}",
            invalid_legacy.id
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["issuer_url"],
        "https://idp.example.com/organizations/v2.0"
    );
    assert_eq!(body["data"]["options"], serde_json::json!({}));
}

#[actix_web::test]
async fn admin_tests_external_auth_provider_draft_params_without_persisting() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
            "client_secret": "super-secret",
            "scopes": "openid email profile",
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["provider"], "OpenID Connect");
    assert_eq!(body["data"]["issuer"], mock_provider.issuer);
    assert_eq!(
        body["data"]["authorization_endpoint"],
        format!("{}/authorize", mock_provider.issuer)
    );
    assert_eq!(
        body["data"]["token_endpoint"],
        format!("{}/token", mock_provider.issuer)
    );
    assert_eq!(body["data"]["jwks_key_count"], 1);
    assert_eq!(body["data"]["checks"][0]["name"], "discovery");
    assert_eq!(body["data"]["checks"][1]["name"], "jwks");

    let providers = external_auth_provider::Entity::find()
        .all(state.writer_db())
        .await
        .expect("providers should query");
    assert!(providers.is_empty());
    let audit_entry = latest_audit_entry(&state, AuditAction::AdminTestExternalAuthProvider).await;
    assert_eq!(audit_entry.user_id, 1);
    assert_eq!(audit_entry.entity_type, "external_auth_provider");
    assert_eq!(audit_entry.entity_name.as_deref(), Some("draft"));
    let details: Value = serde_json::from_str(
        audit_entry
            .details
            .as_deref()
            .expect("audit details should exist"),
    )
    .expect("audit details should parse");
    assert_eq!(details["provider_kind"], "oidc");
    assert_eq!(details["key"], "draft");
    assert_eq!(details["success"], true);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let audit_entry = latest_audit_entry(&state, AuditAction::AdminTestExternalAuthProvider).await;
    let details: Value = serde_json::from_str(
        audit_entry
            .details
            .as_deref()
            .expect("audit details should exist"),
    )
    .expect("audit details should parse");
    assert_eq!(details["provider_kind"], "oidc");
    assert_eq!(details["success"], false);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "display_name": "Saved IDP",
            "issuer_url": mock_provider.issuer,
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let created: Value = test::read_body_json(resp).await;
    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}/test"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["issuer"], mock_provider.issuer);

    let providers = external_auth_provider::Entity::find()
        .all(state.writer_db())
        .await
        .expect("providers should query");
    assert_eq!(providers.len(), 1);

    server.stop(true).await;
}

#[actix_web::test]
async fn admin_external_auth_provider_test_reports_unreachable_discovery_as_unavailable() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers/test")
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "issuer_url": "http://127.0.0.1:9",
            "client_id": TEST_CLIENT_ID,
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 503);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "external_auth.provider_unavailable");
    assert_eq!(body["msg"], "external auth provider is unavailable");
}

#[actix_web::test]
async fn start_login_requires_public_site_url_for_callback_redirect_uri() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, false)
            .await;
    state
        .runtime_config
        .remove(aster_drive::config::site_url::PUBLIC_SITE_URL_KEY);
    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Host", "localhost:8080"))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": "/files" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"],
        ApiErrorCode::ExternalAuthCallbackRedirectUriRequired.as_str()
    );
    assert!(
        body["msg"].as_str().unwrap().contains("public_site_url"),
        "unexpected error message: {}",
        body["msg"]
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn start_login_persists_pkce_flow_and_rejects_replayed_state() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["http://localhost:8080"]"#,
    ));
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let provider_id = external_auth_provider_repo::find_by_kind_key(
        state.writer_db(),
        aster_forge_external_auth::provider::ExternalAuthProviderKind::Oidc,
        &provider_key,
    )
    .await
    .unwrap()
    .unwrap()
    .id;
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "callback_mode": "unified" }))
        .to_request();
    assert_eq!(test::call_service(&app, req).await.status(), 200);

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": "/files?view=grid" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let binding_set_cookie = external_auth::external_auth_binding_set_cookie(&resp);
    assert_eq!(binding_set_cookie.path(), Some("/"));
    assert!(binding_set_cookie.http_only().unwrap_or(false));
    assert_eq!(
        binding_set_cookie.same_site(),
        Some(actix_web::cookie::SameSite::Lax)
    );
    assert_eq!(
        binding_set_cookie.max_age().map(|age| age.whole_seconds()),
        Some(4_200)
    );
    let binding_cookie = format!(
        "{}={}",
        binding_set_cookie.name(),
        binding_set_cookie.value()
    );
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(binding_set_cookie.value().len(), 64);
    assert!(!body.to_string().contains(binding_set_cookie.value()));
    let auth_url = body["data"]["authorization_url"]
        .as_str()
        .expect("authorization url should be returned");
    assert!(auth_url.starts_with(&format!("{}/authorize?", mock_provider.issuer)));

    request_mock_authorize(auth_url).await;
    let authorize_request = mock_provider.last_authorize_request();
    assert!(
        binding_set_cookie
            .name()
            .starts_with("drive-external-sign-in-")
    );
    assert_eq!(authorize_request.response_type, "code");
    assert_eq!(authorize_request.client_id, TEST_CLIENT_ID);
    assert_eq!(
        authorize_request.redirect_uri,
        "http://localhost:8080/api/v1/auth/external-auth/callback"
    );
    assert!(authorize_request.scope.unwrap().contains("openid"));
    assert_eq!(
        authorize_request.code_challenge_method.as_deref(),
        Some("S256")
    );
    assert!(
        authorize_request
            .code_challenge
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    );
    external_auth::remember_external_auth_binding(&authorize_request.state, binding_cookie);

    let callback = format!(
        "/api/v1/auth/external-auth/callback?code=mock-code&state={}",
        authorize_request.state
    );
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header((
            "Cookie",
            external_auth::external_auth_binding_cookie_header(&authorize_request.state),
        ))
        .to_request();
    let first = test::call_service(&app, req).await;
    assert_eq!(first.status(), 302);
    assert!(common::extract_cookie(&first, "drive-access").is_some());
    external_auth::assert_external_auth_binding_cookie_cleared(&first);

    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header((
            "Cookie",
            external_auth::external_auth_binding_cookie_header(&authorize_request.state),
        ))
        .to_request();
    let replay = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&replay);
    assert!(common::extract_cookie(&replay, "drive-access").is_none());

    server.stop(true).await;
}

#[actix_web::test]
async fn callback_mode_switch_preserves_in_flight_redirect_uri_snapshots() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, true).await;
    let provider_id = created["data"]["id"].as_i64().unwrap();
    let provider_key = created_provider_key(&created);

    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "callback_mode": "legacy" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let updated: Value = test::read_body_json(resp).await;
    assert_eq!(updated["data"]["callback_mode"], "legacy");
    assert_eq!(
        updated["data"]["callback_uri"],
        format!("http://localhost:8080/api/v1/auth/external-auth/oidc/{provider_key}/callback")
    );

    let legacy_state = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    assert_eq!(
        mock_provider.last_authorize_request().redirect_uri,
        format!("http://localhost:8080/api/v1/auth/external-auth/oidc/{provider_key}/callback")
    );

    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "callback_mode": "unified" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let resp = finish_oidc_callback(&app, &provider_key, &legacy_state).await;
    assert_eq!(resp.status(), 302);
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert_eq!(
        mock_provider.last_token_redirect_uri(),
        format!("http://localhost:8080/api/v1/auth/external-auth/oidc/{provider_key}/callback")
    );

    let unified_state = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    assert_eq!(
        mock_provider.last_authorize_request().redirect_uri,
        "http://localhost:8080/api/v1/auth/external-auth/callback"
    );

    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "callback_mode": "legacy" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let resp = external_auth::finish_unified_external_auth_callback(&app, &unified_state).await;
    assert_eq!(resp.status(), 302);
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert_eq!(
        mock_provider.last_token_redirect_uri(),
        "http://localhost:8080/api/v1/auth/external-auth/callback"
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_verifies_jwks_and_issues_asterdrive_cookies() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value =
        start_oidc_login(&app, &mock_provider, &provider_key, "/settings/security").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &state_value).await;
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.headers()
            .get("Location")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:8080/settings/security")
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_some());
    assert!(common::extract_cookie(&resp, "drive-csrf").is_some());
    external_auth::assert_external_auth_binding_cookie_cleared(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].identity_namespace, mock_provider.issuer);
    assert_eq!(identities[0].subject, "oidc-subject-1");

    server.stop(true).await;
}

#[actix_web::test]
#[expect(
    clippy::disallowed_methods,
    reason = "TOTP codes must match the server's current time step; the test computes them from the wall clock"
)]
async fn mfa_required_callback_clears_binding_without_issuing_session_cookies() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let first_state = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let first_resp = finish_oidc_callback(&app, &provider_key, &first_state).await;
    let access = common::extract_cookie(&first_resp, "drive-access")
        .expect("first external login should issue an access cookie");

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/start")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let flow_token = body["data"]["flow_token"]
        .as_str()
        .expect("TOTP setup should return a flow token");
    let secret = body["data"]["secret"]
        .as_str()
        .expect("TOTP setup should return a secret");
    let secret_bytes = totp::decode_secret(secret).expect("TOTP secret should decode");
    let code = totp::code_for_time(&secret_bytes, Utc::now()).expect("TOTP code should generate");

    let req = test::TestRequest::post()
        .uri("/api/v1/auth/mfa/totp/setup/finish")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({
            "flow_token": flow_token,
            "code": code,
            "name": "External auth test"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let second_state = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &second_state).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("MFA redirect location should exist");
    assert!(location.starts_with("http://localhost:8080/login?mfa=required"));
    assert!(location.contains("return_path=%2Ffiles"));
    assert!(common::extract_cookie(&resp, "drive-access").is_none());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_none());
    external_auth::assert_external_auth_binding_cookie_cleared(&resp);

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_requires_the_starting_browser_binding_cookie() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;

    let callback =
        format!("/api/v1/auth/external-auth/callback?code=mock-code&state={state_value}");
    let req = test::TestRequest::get().uri(&callback).to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);
    assert!(
        resp.response()
            .cookies()
            .all(|cookie| { !cookie.name().contains("external-sign-in-") }),
        "a callback without the binding cookie cannot name a cookie to clear"
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_none());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_none());

    server.stop(true).await;
}

#[actix_web::test]
async fn invalid_browser_binding_does_not_consume_the_login_flow() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let binding_cookie = external_auth::external_auth_binding_cookie_header(&state_value);
    let cookie_name = external_auth::external_auth_binding_cookie_name(&binding_cookie);

    let callback =
        format!("/api/v1/auth/external-auth/callback?code=mock-code&state={state_value}");
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", format!("{cookie_name}=wrong-browser-secret")))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);

    let resp = external_auth::finish_unified_external_auth_callback(&app, &state_value).await;
    assert_eq!(resp.status(), 302);
    assert!(common::extract_cookie(&resp, "drive-access").is_some());

    server.stop(true).await;
}

#[actix_web::test]
async fn another_login_flows_binding_cookie_is_rejected_without_consuming_either_flow() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let first_state = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let second_state = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let first_cookie = external_auth::external_auth_binding_cookie_header(&first_state);
    let second_cookie = external_auth::external_auth_binding_cookie_header(&second_state);
    assert_ne!(first_cookie, second_cookie);

    let callback =
        format!("/api/v1/auth/external-auth/callback?code=mock-code&state={first_state}");
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", second_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);
    assert!(
        resp.response()
            .cookies()
            .all(|cookie| { !cookie.name().contains("external-sign-in-") }),
        "another browser's live cookie is left in place"
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn tampered_state_is_rejected_without_consuming_the_original_flow() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let binding_cookie = external_auth::external_auth_binding_cookie_header(&state_value);
    let tampered_state = format!("{state_value}x");

    let callback =
        format!("/api/v1/auth/external-auth/callback?code=mock-code&state={tampered_state}");
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", binding_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);
    assert!(
        resp.response()
            .cookies()
            .all(|cookie| { !cookie.name().contains("external-sign-in-") }),
        "an unknown state leaves the browser's live flow cookie in place"
    );

    // The original flow was not consumed by the tampered state.
    let resp = external_auth::finish_unified_external_auth_callback(&app, &state_value).await;
    assert_eq!(resp.status(), 302);
    assert!(common::extract_cookie(&resp, "drive-access").is_some());

    server.stop(true).await;
}

#[actix_web::test]
async fn callback_missing_state_does_not_clear_unrelated_binding_cookie() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let binding_cookie = external_auth::external_auth_binding_cookie_header(&state_value);

    let callback =
        format!("/api/v1/auth/external-auth/oidc/{provider_key}/callback?code=mock-code");
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", binding_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);
    assert!(
        resp.response()
            .cookies()
            .all(|cookie| !cookie.name().starts_with("aster_external_auth_"))
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn browser_binding_cookie_is_secure_for_https_public_origin() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::site_url::PUBLIC_SITE_URL_KEY,
        r#"["https://localhost:8080"]"#,
    ));

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Origin", "https://localhost:8080"))
        .set_json(serde_json::json!({ "return_path": "/files" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let cookie = external_auth::external_auth_binding_set_cookie(&resp);
    assert!(cookie.secure().unwrap_or(false));
    assert!(cookie.name().starts_with("__Host-drive-"));

    server.stop(true).await;
}

#[actix_web::test]
async fn microsoft_callback_missing_email_uses_local_email_verification_flow() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("microsoft-subject-1");
    mock_provider.clear_email();

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let mut provider_model =
        microsoft_external_auth_provider_model("microsoft-test", &mock_provider.issuer, true);
    provider_model.auto_provision_enabled = Set(true);
    let provider = provider_model
        .insert(state.writer_db())
        .await
        .expect("Microsoft provider should insert");

    let state_value = start_microsoft_login(&app, &mock_provider, &provider.key, "/files").await;
    let authorize_request = mock_provider.last_authorize_request();
    assert_eq!(
        authorize_request.redirect_uri,
        format!(
            "http://localhost:8080/api/v1/auth/external-auth/microsoft/{}/callback",
            provider.key
        )
    );
    let scope = authorize_request
        .scope
        .as_deref()
        .expect("Microsoft OIDC authorization request should include scopes");
    assert!(scope.split_whitespace().any(|item| item == "openid"));
    assert!(scope.split_whitespace().any(|item| item == "profile"));
    assert!(scope.split_whitespace().any(|item| item == "email"));

    let resp = finish_microsoft_callback(&app, &provider.key, &state_value).await;
    assert!(
        resp.response().cookies().all(|cookie| {
            !(cookie.name().contains("external-sign-in-") && cookie.value().is_empty())
        }),
        "the pending mail step keeps the binding cookie"
    );
    let flow_token = oidc_email_required_flow(&resp);
    assert!(!flow_token.is_empty());

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_disabled_user_with_existing_identity() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("disabled-subject");
    mock_provider.set_email("disabled@example.com");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let disabled_user_id = admin_create_user!(
        app,
        admin_token,
        "disabled-user",
        "disabled@example.com",
        "password123"
    );
    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, false).await;
    let provider_key = created_provider_key(&created);
    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");
    external_auth::insert_forge_identity(
        state.writer_db(),
        disabled_user_id,
        provider_id,
        &mock_provider.issuer,
        "disabled-subject",
        Some("disabled@example.com"),
        Some("Disabled User"),
    )
    .await;
    disable_user(&state, disabled_user_id).await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_allows_existing_identity_without_email_claim() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("linked-no-email-subject");
    mock_provider.clear_email();

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let linked_user_id = admin_create_user!(
        app,
        admin_token,
        "linked-no-email",
        "linked-no-email@example.com",
        "password123"
    );
    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, false).await;
    let provider_key = created_provider_key(&created);
    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");
    external_auth::insert_forge_identity(
        state.writer_db(),
        linked_user_id,
        provider_id,
        &mock_provider.issuer,
        "linked-no-email-subject",
        None,
        Some("Linked No Email"),
    )
    .await;

    // This positive compatibility case explicitly opts out of provider email restrictions.
    // Existing subject bindings can sign in without a fresh email where the product allows it.
    let mut policy = external_auth_provider_repo::find_by_id(state.writer_db(), provider_id)
        .await
        .unwrap()
        .into_active_model();
    policy.require_email_verified = Set(false);
    policy.allowed_domains = Set(None);
    policy.update(state.writer_db()).await.unwrap();

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.headers()
            .get("Location")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:8080/files")
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_some());

    server.stop(true).await;
}

#[actix_web::test]
async fn registration_closed_rejects_new_oidc_identity_before_mail_step() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("manual-registration-closed-subject");
    mock_provider.set_email("manual-registration-closed@example.com");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions::mock(&mock_provider.issuer),
    )
    .await;
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::auth_runtime::AUTH_ALLOW_USER_REGISTRATION_KEY,
        "false",
    ));

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .expect("account count should query"),
        1
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn no_email_claim_can_register_after_local_email_verification() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("fallback-provision-subject");
    mock_provider.clear_email();

    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions::mock(&mock_provider.issuer),
    )
    .await;

    let state_value =
        start_oidc_login(&app, &mock_provider, &provider_key, "/settings/security").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);

    assert_start_oidc_email_verification_ok(&app, &flow_token, "fallback-provision@example.com")
        .await;
    let token = latest_oidc_email_verification_token(&state, &mailbox).await;
    let resp = confirm_oidc_email_verification(&app, &token).await;
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.headers()
            .get("Location")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:8080/settings/security")
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_some());

    let user = aster_drive::db::repository::user_repo::find_by_email(
        state.writer_db(),
        state.account_store(),
        "fallback-provision@example.com",
    )
    .await
    .expect("user should query")
    .expect("OIDC verified email should create user");
    assert!(user.email_verified_at.is_some());
    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].account_id, user.id);
    assert_eq!(identities[0].subject, "fallback-provision-subject");
    assert_eq!(
        identities[0].email_snapshot.as_deref(),
        Some("fallback-provision@example.com")
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn auto_provision_retries_username_collision_with_random_suffix() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("username-collision-subject");
    mock_provider.set_email("username-collision@example.com");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    admin_create_user!(
        app,
        admin_token,
        "oidctest",
        "existing-oidc-name@example.com",
        "password123"
    );
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_eq!(resp.status(), 302);
    assert!(common::extract_cookie(&resp, "drive-access").is_some());

    let user = aster_drive::db::repository::user_repo::find_by_email(
        state.writer_db(),
        state.account_store(),
        "username-collision@example.com",
    )
    .await
    .expect("user should query")
    .expect("OIDC auto-provision should create user");
    assert_ne!(user.username, "oidctest");
    assert!(user.username.starts_with("oidctest-"));
    assert!(user.username.len() <= 16);

    let identities = forge_external_auth_identities::Entity::find()
        .filter(forge_external_auth_identities::Column::Subject.eq("username-collision-subject"))
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].account_id, user.id);
    assert!(
        state
            .policy_snapshot
            .resolve_default_policy_group_id(user.id)
            .is_some()
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn no_email_claim_falls_back_to_local_email_verification_for_existing_user_link() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("fallback-link-subject");
    mock_provider.clear_email();

    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let linked_user_id = admin_create_user!(
        app,
        admin_token,
        "fb-link-user",
        "fallback-link@example.com",
        "password123"
    );
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            auto_link_verified_email_enabled: true,
            ..TestOidcProviderOptions::mock(&mock_provider.issuer)
        },
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);

    assert_start_oidc_email_verification_ok(&app, &flow_token, "fallback-link@example.com").await;
    let token = latest_oidc_email_verification_token(&state, &mailbox).await;
    let resp = confirm_oidc_email_verification(&app, &token).await;
    let pending = oidc_link_required_pending(&resp);

    let (_, binding_cookie) = external_auth::recovery_pending_cookie(&token);
    let login = common::expect_authenticated_login(
        local::login(&state, "fb-link-user", "password123", None, None)
            .await
            .expect("existing user should sign in to link"),
    );
    let bearer = format!("Bearer {}", login.access_token);
    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/auth/external-auth/link?pending={pending}"
        ))
        .insert_header(("Authorization", bearer.clone()))
        .insert_header(("Cookie", binding_cookie.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/external-auth/link")
        .insert_header(("Authorization", bearer))
        .insert_header(("Cookie", binding_cookie))
        .set_json(serde_json::json!({ "pending": pending }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].account_id, linked_user_id);
    assert_eq!(identities[0].subject, "fallback-link-subject");

    server.stop(true).await;
}

#[actix_web::test]
async fn manual_email_verification_can_link_existing_user_without_auto_link_enabled() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("manual-email-link-subject");
    mock_provider.clear_email();

    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let linked_user_id = admin_create_user!(
        app,
        admin_token,
        "manual-mail-link",
        "manual-email-link@example.com",
        "password123"
    );
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions::mock(&mock_provider.issuer),
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);

    assert_start_oidc_email_verification_ok(&app, &flow_token, "manual-email-link@example.com")
        .await;
    let token = latest_oidc_email_verification_token(&state, &mailbox).await;
    let resp = confirm_oidc_email_verification(&app, &token).await;
    let pending = oidc_link_required_pending(&resp);

    let (_, binding_cookie) = external_auth::recovery_pending_cookie(&token);
    let login = common::expect_authenticated_login(
        local::login(&state, "manual-mail-link", "password123", None, None)
            .await
            .expect("existing user should sign in to link"),
    );
    let bearer = format!("Bearer {}", login.access_token);
    let req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/auth/external-auth/link?pending={pending}"
        ))
        .insert_header(("Authorization", bearer.clone()))
        .insert_header(("Cookie", binding_cookie.clone()))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/external-auth/link")
        .insert_header(("Authorization", bearer))
        .insert_header(("Cookie", binding_cookie))
        .set_json(serde_json::json!({ "pending": pending }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].account_id, linked_user_id);
    assert_eq!(identities[0].subject, "manual-email-link-subject");

    server.stop(true).await;
}

#[actix_web::test]
async fn oidc_email_verification_respects_global_registration_setting() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("fallback-registration-closed-subject");
    mock_provider.clear_email();

    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions::mock(&mock_provider.issuer),
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::auth_runtime::AUTH_ALLOW_USER_REGISTRATION_KEY,
        "false",
    ));

    let resp = start_oidc_email_verification(
        &app,
        &flow_token,
        "registration-closed-fallback@example.com",
    )
    .await;
    assert_eq!(resp.status(), 403);
    assert!(common::extract_cookie(&resp, "drive-access").is_none());
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["code"], "auth.registration_disabled");
    assert_eq!(body["msg"], "new user registration is disabled");
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    assert!(mailbox.messages().is_empty());

    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .expect("account count should query"),
        1
    );
    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn oidc_email_verification_enforces_entered_email_domain() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("fallback-domain-subject");
    mock_provider.clear_email();

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            auto_provision_enabled: true,
            ..TestOidcProviderOptions::mock(&mock_provider.issuer)
        },
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);

    let resp = start_oidc_email_verification(&app, &flow_token, "user@example.org").await;
    assert_eq!(resp.status(), 403);
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .expect("account count should query"),
        1
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn oidc_email_verification_rejects_replay() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("fallback-replay-subject");
    mock_provider.clear_email();

    let (state, mailbox) = common::setup_with_mailbox().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            auto_provision_enabled: true,
            ..TestOidcProviderOptions::mock(&mock_provider.issuer)
        },
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    let flow_token = oidc_email_required_flow(&resp);
    assert_start_oidc_email_verification_ok(&app, &flow_token, "fallback-replay@example.com").await;
    let token = latest_oidc_email_verification_token(&state, &mailbox).await;

    let resp = confirm_oidc_email_verification(&app, &token).await;
    assert_eq!(resp.status(), 302);
    assert!(
        common::extract_cookie(&resp, "drive-access").is_some(),
        "first confirmation should sign in; location: {:?}",
        resp.headers().get("Location")
    );
    let resp = confirm_oidc_email_verification(&app, &token).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .expect("replay redirect should have location");
    assert_eq!(
        location,
        "http://localhost:8080/login?external_auth=email_verification_invalid"
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_none());
    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_flow_after_provider_disabled() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let created =
        create_external_auth_provider(&app, &admin_token, &mock_provider.issuer, true, true).await;
    let provider_key = created_provider_key(&created);
    let provider_id = created["data"]["id"]
        .as_i64()
        .expect("provider id should be returned");
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;

    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{provider_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin_token)))
        .insert_header(common::csrf_header_for(&admin_token))
        .set_json(serde_json::json!({ "enabled": false }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);
    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_audience_mismatch() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_audience("wrong-client-id");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_oversized_subject_before_db_write() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject(&"s".repeat(256));

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_nonce_mismatch() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    mock_provider.set_nonce_override(Some("wrong-nonce".to_string()));
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_provider_key_mismatch() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, "other", &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn legacy_callback_rejects_provider_kind_mismatch() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let callback = format!(
        "/api/v1/auth/external-auth/google/{provider_key}/callback?code=mock-code&state={state_value}"
    );
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header((
            "Cookie",
            external_auth::external_auth_binding_cookie_header(&state_value),
        ))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_enforces_allowed_domains() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("domain-subject");
    mock_provider.set_email("domain-user@example.com");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            auto_provision_enabled: true,
            allowed_domains: vec!["example.org".to_string()],
            ..TestOidcProviderOptions::mock(&mock_provider.issuer)
        },
    )
    .await;

    let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_oidc_error_redirect(&resp);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .expect("account count should query"),
        1
    );

    server.stop(true).await;
}

#[actix_web::test]
async fn oidc_links_can_be_listed_and_deleted_after_login() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    mock_provider.set_subject("links-subject");
    mock_provider.set_email("links-user@example.com");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;

    let state_value =
        start_oidc_login(&app, &mock_provider, &provider_key, "/settings/security").await;
    let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
    assert_eq!(resp.status(), 302);
    let access_token =
        common::extract_cookie(&resp, "drive-access").expect("access cookie should be set");

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/external-auth/links")
        .insert_header(("Cookie", common::access_cookie_header(&access_token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    let links = body["data"]
        .as_array()
        .expect("links response should be an array");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["provider_key"], provider_key);
    assert_eq!(links[0]["subject"], "links-subject");
    let link_id = links[0]["id"].as_i64().expect("link id should exist");

    let req = test::TestRequest::delete()
        .uri(&format!("/api/v1/auth/external-auth/links/{link_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&access_token)))
        .insert_header(common::csrf_header_for(&access_token))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);

    let req = test::TestRequest::get()
        .uri("/api/v1/auth/external-auth/links")
        .insert_header(("Cookie", common::access_cookie_header(&access_token)))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 0);

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

#[actix_web::test]
async fn finish_callback_rejects_issuer_mismatch_after_id_token_verification() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key =
        create_external_auth_provider_key(&app, &admin_token, &mock_provider.issuer, true, true)
            .await;
    mock_provider.set_issuer_override(Some("http://evil.example.test".to_string()));

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": "/" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let binding_cookie = external_auth::external_auth_binding_cookie_from_response(&resp);
    let body: Value = test::read_body_json(resp).await;
    request_mock_authorize(body["data"]["authorization_url"].as_str().unwrap()).await;
    let state_value = mock_provider.last_authorize_request().state;

    let callback = format!(
        "/api/v1/auth/external-auth/oidc/{provider_key}/callback?code=mock-code&state={state_value}"
    );
    let req = test::TestRequest::get()
        .uri(&callback)
        .insert_header(("Cookie", binding_cookie))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 302);
    let location = resp
        .headers()
        .get("Location")
        .and_then(|value| value.to_str().ok())
        .unwrap();
    assert!(location.starts_with("http://localhost:8080/login?external_auth=error"));
    assert!(common::extract_cookie(&resp, "drive-access").is_none());

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert!(identities.is_empty());

    server.stop(true).await;
}

/// Dex 容器端到端 smoke：真实 discovery/JWKS/auth-code/token 交换链路。
///
#[actix_web::test]
async fn dex_container_authorization_code_login_e2e() {
    use testcontainers::{
        GenericImage, ImageExt,
        core::{IntoContainerPort, WaitFor},
        runners::AsyncRunner,
    };

    let (dex_port, listener) = reserve_localhost_port();
    let dex_issuer = format!("http://127.0.0.1:{dex_port}");

    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    let provider_key = create_external_auth_provider_with_key(
        &app,
        &admin_token,
        TestOidcProviderOptions {
            auto_provision_enabled: true,
            ..TestOidcProviderOptions::mock(&dex_issuer)
        },
    )
    .await;
    let config = dex_config(&dex_issuer, &provider_key);
    drop(listener);

    let _container = GenericImage::new("ghcr.io/dexidp/dex", DEX_TEST_IMAGE_TAG)
        .with_wait_for(WaitFor::message_on_either_std("listening on"))
        .with_mapped_port(dex_port, 5556.tcp())
        .with_copy_to("/etc/dex/config.asterdrive-test.yaml", config.into_bytes())
        .with_cmd(["dex", "serve", "/etc/dex/config.asterdrive-test.yaml"])
        .start()
        .await
        .expect("failed to start Dex OIDC container");
    wait_for_dex_discovery(&dex_issuer).await;

    let req = test::TestRequest::post()
        .uri(&format!(
            "/api/v1/auth/external-auth/oidc/{provider_key}/start"
        ))
        .insert_header(("Origin", TEST_BROWSER_ORIGIN))
        .set_json(serde_json::json!({ "return_path": "/settings/security" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let binding_cookie = external_auth::external_auth_binding_cookie_from_response(&resp);
    let body: Value = test::read_body_json(resp).await;
    let authorization_url = body["data"]["authorization_url"]
        .as_str()
        .expect("authorization url should be returned");

    let callback_url =
        complete_dex_password_login(&dex_issuer, &provider_key, authorization_url).await;
    let parsed_callback = reqwest::Url::parse(&callback_url).expect("callback URL should parse");
    let callback_path_and_query = parsed_callback[url::Position::BeforePath..].to_string();
    let req = test::TestRequest::get()
        .uri(&callback_path_and_query)
        .insert_header(("Cookie", binding_cookie))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 302);
    assert_eq!(
        resp.headers()
            .get("Location")
            .and_then(|value| value.to_str().ok()),
        Some("http://localhost:8080/settings/security")
    );
    assert!(common::extract_cookie(&resp, "drive-access").is_some());
    assert!(common::extract_cookie(&resp, "drive-refresh").is_some());
    assert!(common::extract_cookie(&resp, "drive-csrf").is_some());

    let identities = forge_external_auth_identities::Entity::find()
        .all(state.writer_db())
        .await
        .expect("identities should query");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].identity_namespace, dex_issuer);
    assert_eq!(identities[0].subject, DEX_TEST_USER_SUBJECT);
    assert_eq!(
        identities[0].email_snapshot.as_deref(),
        Some(DEX_TEST_USER_EMAIL)
    );
}
