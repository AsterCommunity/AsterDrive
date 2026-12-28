//! OIDC `email_verified_claim` overrides: a configured custom claim is read from the verified
//! ID token as a name, a dotted path or a JSON pointer, and accepts a string boolean.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use crate::{common, external_auth};

use aster_drive_model::entities::forge_external_auth_identities;
use external_auth::oidc::*;
use sea_orm::EntityTrait;

#[actix_web::test]
async fn oidc_email_verified_claim_override_is_read_from_id_token_claims() {
    let (mock_provider, server) = start_mock_external_auth_provider().await;
    let state = common::setup().await;
    configure_oidc_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);

    let cases = [
        (
            "custom bool",
            "custom_verified",
            serde_json::json!({ "custom_verified": true }),
        ),
        (
            "dotted path",
            "verification.email_verified",
            serde_json::json!({ "verification": { "email_verified": true } }),
        ),
        (
            "json pointer",
            "/attributes/verified",
            serde_json::json!({ "attributes": { "verified": true } }),
        ),
        (
            "string boolean",
            "custom_verified",
            serde_json::json!({ "custom_verified": "true" }),
        ),
    ];

    for (index, (case, claim, extra_claims)) in cases.into_iter().enumerate() {
        mock_provider.set_subject(&format!("oidc-claim-subject-{index}"));
        mock_provider.set_email(&format!("oidc-claim-{index}@example.com"));
        mock_provider.clear_email_verified_claim();
        mock_provider.set_extra_claims(extra_claims);
        let provider_key = create_external_auth_provider_with_key(
            &app,
            &admin_token,
            TestOidcProviderOptions {
                display_name_prefix: case.replace(' ', "-"),
                auto_provision_enabled: true,
                require_email_verified: true,
                email_verified_claim: Some(claim.to_string()),
                ..TestOidcProviderOptions::mock(&mock_provider.issuer)
            },
        )
        .await;

        let state_value = start_oidc_login(&app, &mock_provider, &provider_key, "/files").await;
        let resp = finish_oidc_callback(&app, &provider_key, &state_value).await;
        assert_eq!(resp.status(), 302, "{case}: callback should redirect");
        assert!(
            common::extract_cookie(&resp, "drive-access").is_some(),
            "{case}: a verified custom claim should sign in without the mail step; location: {:?}",
            resp.headers().get("Location")
        );
        let identities = forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .expect("identities query should succeed");
        assert_eq!(
            identities.len(),
            index + 1,
            "{case}: the verified identity should be linked"
        );
    }

    server.stop(true).await;
}
