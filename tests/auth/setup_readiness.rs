//! Account-creation entrypoints require the system to be in the `ready` setup state: invitation
//! acceptance and administrator user creation fail before any account is written while setup is
//! incomplete, like public registration already does.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]

use crate::common;

use actix_web::test;
use aster_drive::api::api_error_code::ApiErrorCode;
use aster_drive::runtime::PrimaryAppState;
use aster_drive::services::system_setup::{SystemSetupState, state as setup_state};
use aster_forge_db::ExecuteSql as _;
use serde_json::Value;

type Response = actix_web::dev::ServiceResponse<actix_web::body::BoxBody>;

async fn disable_default_storage_group(state: &PrimaryAppState) {
    state
        .writer_db()
        .execute_sql("UPDATE storage_policy_groups SET is_default = FALSE;")
        .await
        .expect("default storage group should clear");
}

async fn login(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    username: &str,
) -> String {
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": username,
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "admin login should succeed");
    common::extract_cookie(&resp, "drive-access").expect("access cookie")
}

async fn accept_invitation(
    app: &impl actix_web::dev::Service<
        actix_http::Request,
        Response = Response,
        Error = actix_web::Error,
    >,
    token: &str,
) -> Response {
    let req = test::TestRequest::post()
        .uri(&format!("/api/v1/auth/invitations/{token}/accept"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "inviteduser",
            "password": "password123"
        }))
        .to_request();
    test::call_service(app, req).await
}

#[actix_web::test]
async fn invitation_acceptance_requires_ready_setup() {
    // NeedsAdmin: the guard wins before the invitation token is looked up.
    let state = common::setup().await;
    assert_eq!(
        setup_state(state.writer_db()).await.unwrap(),
        SystemSetupState::NeedsAdmin
    );
    let app = create_test_app!(state.clone());
    let resp = accept_invitation(&app, "not-a-real-token").await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"],
        ApiErrorCode::ValidationSystemNotInitialized.as_str()
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        0
    );

    // NeedsStorage: a real invitation from the admin still cannot create its account.
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    common::configure_test_mail_delivery(&state);
    disable_default_storage_group(&state).await;
    aster_drive::services::auth::local::setup(&state, "admin", "admin@example.com", "password123")
        .await
        .expect("administrator setup");
    assert_eq!(
        setup_state(state.writer_db()).await.unwrap(),
        SystemSetupState::NeedsStorage
    );
    let app = create_test_app!(state.clone());
    let admin_access = login(&app, "admin").await;
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/users/invitations")
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "email": "invited@example.com" }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 201, "admin should issue the invitation");
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    let message = mailbox
        .last_message()
        .expect("invitation mail should be delivered");
    let (_, rest) = message
        .text_body
        .split_once("/invite#token=")
        .expect("invitation mail should carry the fragment link");
    let token: String = rest
        .chars()
        .take_while(|ch| !matches!(ch, '"' | '\'' | '<' | '>' | '&' | ' ' | '\r' | '\n'))
        .collect();
    let resp = accept_invitation(&app, &token).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"],
        ApiErrorCode::ValidationSystemNotInitialized.as_str()
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        1,
        "only the administrator account should exist"
    );
}

#[actix_web::test]
async fn administrator_account_creation_requires_ready_setup() {
    // NeedsAdmin.
    let state = common::setup().await;
    let error = aster_drive::services::user::account::create(
        &state,
        aster_drive::services::user::account::CreateUserInput {
            username: "earlyuser",
            email: "earlyuser@example.com",
            password: Some("password123"),
            must_change_password: Some(false),
        },
    )
    .await
    .expect_err("NeedsAdmin must refuse account creation");
    assert_eq!(
        error.api_error_code(),
        ApiErrorCode::ValidationSystemNotInitialized
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        0
    );

    // NeedsStorage, through the admin API.
    let state = common::setup().await;
    disable_default_storage_group(&state).await;
    aster_drive::services::auth::local::setup(&state, "admin", "admin@example.com", "password123")
        .await
        .expect("administrator setup");
    assert_eq!(
        setup_state(state.writer_db()).await.unwrap(),
        SystemSetupState::NeedsStorage
    );
    let app = create_test_app!(state.clone());
    let admin_access = login(&app, "admin").await;
    let req = test::TestRequest::post()
        .uri("/api/v1/admin/users")
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({
            "username": "earlyuser",
            "email": "earlyuser@example.com",
            "password": "password123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 400);
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(
        body["code"],
        ApiErrorCode::ValidationSystemNotInitialized.as_str()
    );
    assert_eq!(
        aster_drive::db::repository::account_profile_repo::count_live(state.writer_db())
            .await
            .unwrap(),
        1
    );

    // Ready: administrator creation succeeds.
    let state = common::setup().await;
    aster_drive::services::auth::local::setup(&state, "admin", "admin@example.com", "password123")
        .await
        .expect("administrator setup");
    assert_eq!(
        setup_state(state.writer_db()).await.unwrap(),
        SystemSetupState::Ready
    );
    let user = aster_drive::services::user::account::create(
        &state,
        aster_drive::services::user::account::CreateUserInput {
            username: "readyuser",
            email: "readyuser@example.com",
            password: Some("password123"),
            must_change_password: Some(false),
        },
    )
    .await
    .expect("ready system should create the account");
    assert_eq!(user.user.username, "readyuser");
}
