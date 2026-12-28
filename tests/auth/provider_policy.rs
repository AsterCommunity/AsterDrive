//! Admin API for Forge's `ProviderPolicy` fields: authoritative domains and the Microsoft
//! trusted tenant are persisted, normalized, validated, and cleared through nullable patches.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};

use actix_web::test;
use serde_json::Value;

const TENANT_A: &str = "11111111-2222-3333-4444-555555555555";
const TENANT_B: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";

async fn fixture() -> (aster_drive::runtime::PrimaryAppState, String) {
    let state = common::setup().await;
    external_auth::oidc::configure_oidc_public_site_url(&state);
    aster_drive::services::auth::local::setup(&state, "admin", "admin@example.com", "password123")
        .await
        .expect("administrator setup");
    let app = create_test_app!(state.clone());
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": "admin",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let access = common::extract_cookie(&resp, "drive-access").expect("access cookie");
    (state, access)
}

#[actix_web::test]
async fn provider_policy_fields_are_validated_and_normalized() {
    let (state, admin) = fixture().await;
    let app = create_test_app!(state.clone());

    // Non-Microsoft providers store authoritative domains but reject a trusted tenant.
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "display_name": "OIDC",
            "issuer_url": "https://idp.example.com",
            "client_id": "client",
            "authoritative_domains": ["Example.COM"],
            "trusted_tenant": TENANT_A
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400, "trusted tenant on OIDC must fail");
    let body: Value = test::read_body_json(resp).await;
    assert!(
        body["msg"]
            .as_str()
            .unwrap_or_default()
            .contains("trusted_tenant"),
        "{body}"
    );

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "provider_kind": "oidc",
            "display_name": "OIDC",
            "issuer_url": "https://idp.example.com",
            "client_id": "client",
            "authoritative_domains": ["Example.COM"]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["data"]["authoritative_domains"],
        serde_json::json!(["example.com"])
    );
    assert_eq!(body["data"]["trusted_tenant"], Value::Null);
    let oidc_id = body["data"]["id"].as_i64().unwrap();

    // Clearing authoritative domains.
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/external-auth/providers/{oidc_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "authoritative_domains": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["authoritative_domains"], serde_json::json!([]));

    // Microsoft trusted tenant must be the configured single tenant.
    for tenant in ["common", TENANT_B] {
        let req = test::TestRequest::post()
            .uri("/api/v1/admin/external-auth/providers")
            .insert_header(("Cookie", common::access_cookie_header(&admin)))
            .insert_header(common::csrf_header_for(&admin))
            .set_json(serde_json::json!({
                "provider_kind": "microsoft",
                "display_name": "Microsoft",
                "options": { "microsoft": { "tenant": TENANT_A } },
                "client_id": "client",
                "trusted_tenant": tenant
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 400, "tenant {tenant} must be refused");
        let body: Value = test::read_body_json(resp).await;
        assert!(
            body["msg"]
                .as_str()
                .unwrap_or_default()
                .contains("trusted_tenant"),
            "{body}"
        );
    }

    let req = test::TestRequest::post()
        .uri("/api/v1/admin/external-auth/providers")
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "provider_kind": "microsoft",
            "display_name": "Microsoft",
            "options": { "microsoft": { "tenant": TENANT_A } },
            "client_id": "client",
            "trusted_tenant": TENANT_A.to_uppercase(),
            "authoritative_domains": ["Corp.Example"]
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["trusted_tenant"], TENANT_A);
    assert_eq!(
        body["data"]["authoritative_domains"],
        serde_json::json!(["corp.example"])
    );
    let microsoft_id = body["data"]["id"].as_i64().unwrap();

    // Changing the configured tenant without clearing the trusted tenant is refused.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{microsoft_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "options": { "microsoft": { "tenant": TENANT_B } }
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400, "stale trusted tenant must be refused");

    // Updating both together succeeds and normalizes the tenant.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{microsoft_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({
            "options": { "microsoft": { "tenant": TENANT_B } },
            "trusted_tenant": TENANT_B
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["trusted_tenant"], TENANT_B.to_lowercase());

    // Clearing the trusted tenant keeps the provider usable.
    let req = test::TestRequest::patch()
        .uri(&format!(
            "/api/v1/admin/external-auth/providers/{microsoft_id}"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&admin)))
        .insert_header(common::csrf_header_for(&admin))
        .set_json(serde_json::json!({ "trusted_tenant": null }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["trusted_tenant"], Value::Null);
}
