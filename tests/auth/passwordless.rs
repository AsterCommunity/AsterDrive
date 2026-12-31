//! External accounts without a local password: `/auth/me` reports `has_password`, a first
//! password is set without a current one (proven by the recent sign-in), and an account that has
//! one must prove it.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use crate::{common, external_auth};

use actix_web::test;
use external_auth::oauth2::*;
use serde_json::{Value, json};

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

async fn get_me(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
) -> Value {
    let req = test::TestRequest::get()
        .uri("/api/v1/auth/me")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200);
    test::read_body_json(resp).await
}

async fn change_password(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    access: &str,
    current_password: Option<&str>,
    new_password: &str,
) -> Response {
    let mut body = json!({ "new_password": new_password });
    if let Some(current_password) = current_password {
        body["current_password"] = json!(current_password);
    }
    let req = test::TestRequest::put()
        .uri("/api/v1/auth/password")
        .insert_header(("Cookie", common::access_cookie_header(access)))
        .insert_header(common::csrf_header_for(access))
        .set_json(body)
        .to_request();
    test::call_service(app, req).await
}

#[actix_web::test]
async fn external_passwordless_account_sets_a_first_password_without_a_current_one() {
    let (mock_provider, server) = start_mock_oauth2_provider().await;
    let state = common::setup().await;
    configure_oauth2_public_site_url(&state);
    let app = create_test_app!(state);
    let (admin_token, _) = register_and_login!(app);
    let created = create_oauth2_provider_with(
        &app,
        &admin_token,
        TestOAuth2ProviderOptions {
            auto_provision_enabled: true,
            ..TestOAuth2ProviderOptions::mock(&mock_provider.base_url)
        },
    )
    .await;
    let provider_key = created_provider_key(&created);

    let state_value = start_oauth2_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &state_value).await;
    assert_eq!(resp.status(), 302);
    let access = common::extract_cookie(&resp, "drive-access")
        .expect("external sign-in should issue a session");
    let me = get_me(&app, &access).await;
    assert_eq!(me["data"]["has_password"], false);
    assert_eq!(
        me["data"]["must_change_password"], false,
        "Drive leaves external accounts passwordless by default"
    );

    // A first password: no current_password is sent.
    let changed = change_password(&app, &access, None, "firstpass123").await;
    assert_eq!(changed.status(), 200, "first password should be accepted");
    let changed_access = common::extract_cookie(&changed, "drive-access")
        .expect("password change should rotate the session");
    let me = get_me(&app, &changed_access).await;
    assert_eq!(me["data"]["has_password"], true);

    // The account has a password now: omitting current_password is refused with the typed code.
    let refused = change_password(&app, &changed_access, None, "secondpass123").await;
    assert_eq!(refused.status(), 400);
    let body: Value = test::read_body_json(refused).await;
    assert_eq!(body["code"], "auth.current_password_required");

    // A current password changes it as usual.
    let changed =
        change_password(&app, &changed_access, Some("firstpass123"), "secondpass123").await;
    assert_eq!(changed.status(), 200);

    // The local password now signs in.
    let login = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({
                "identifier": "oauth2test",
                "password": "secondpass123"
            }))
            .to_request(),
    )
    .await;
    assert_eq!(login.status(), 200);

    server.stop(true).await;
}

#[actix_web::test]
async fn opt_in_external_first_password_requires_it_at_first_sign_in() {
    let (mock_provider, server) = start_mock_oauth2_provider().await;
    let state = common::setup().await;
    configure_oauth2_public_site_url(&state);
    let app = create_test_app!(state.clone());
    let (admin_token, _) = register_and_login!(app);
    state.runtime_config.apply(common::system_config_model(
        aster_drive::config::auth_runtime::AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY,
        "true",
    ));
    let created = create_oauth2_provider_with(
        &app,
        &admin_token,
        TestOAuth2ProviderOptions {
            auto_provision_enabled: true,
            ..TestOAuth2ProviderOptions::mock(&mock_provider.base_url)
        },
    )
    .await;
    let provider_key = created_provider_key(&created);

    let state_value = start_oauth2_login(&app, &mock_provider, &provider_key, "/").await;
    let resp = external_auth::finish_unified_external_auth_callback(&app, &state_value).await;
    assert_eq!(resp.status(), 302);
    let access = common::extract_cookie(&resp, "drive-access")
        .expect("external sign-in should issue a session");
    let me = get_me(&app, &access).await;
    assert_eq!(me["data"]["has_password"], false);
    assert_eq!(
        me["data"]["must_change_password"], true,
        "the opt-in setting requires a first local password"
    );

    // The restricted session may set the first local password without a current one.
    let changed = change_password(&app, &access, None, "firstpass123").await;
    assert_eq!(changed.status(), 200);
    let changed_access = common::extract_cookie(&changed, "drive-access")
        .expect("password change should rotate the session");
    let me = get_me(&app, &changed_access).await;
    assert_eq!(me["data"]["must_change_password"], false);
    assert_eq!(me["data"]["has_password"], true);

    server.stop(true).await;
}

#[actix_web::test]
async fn account_with_a_password_answers_the_typed_code_when_current_is_omitted() {
    let state = common::setup().await;
    let app = create_test_app!(state);
    let (access, _) = register_and_login!(app);

    let refused = change_password(&app, &access, None, "newpass1234").await;
    assert_eq!(refused.status(), 400);
    let body: Value = test::read_body_json(refused).await;
    assert_eq!(body["code"], "auth.current_password_required");

    // Nothing was written: the original password still signs in.
    let login = test::call_service(
        &app,
        test::TestRequest::post()
            .uri("/api/v1/auth/login")
            .peer_addr("127.0.0.1:12345".parse().unwrap())
            .set_json(json!({
                "identifier": "testuser",
                "password": "password123"
            }))
            .to_request(),
    )
    .await;
    assert_eq!(login.status(), 200);
}
