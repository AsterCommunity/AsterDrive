//! Reset and administrator password-change boundaries from Forge #1021:
//! an `Assumed` account's reset keeps its credentials, and a required password change ends a
//! due access review.

#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use crate::{common, external_auth};

use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::test;
use aster_drive::db::repository::{external_auth_provider_repo, passkey_repo, webdav_account_repo};
use aster_drive::runtime::PrimaryAppState;
use aster_drive_model::entities::{forge_external_auth_identities, passkey, webdav_account};
use aster_drive_model::types::StoredPasskeyCredential;
use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::EmailStanding;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use serde_json::Value;

async fn login_response<S, B, E>(
    app: &S,
    identifier: &str,
    password: &str,
) -> (StatusCode, Option<String>, Value)
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/login")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "identifier": identifier,
            "password": password
        }))
        .to_request();
    let resp = test::call_service(app, req).await;
    let status = resp.status();
    let access = common::extract_cookie(&resp, "drive-access");
    let body: Value = test::read_body_json(resp).await;
    (status, access, body)
}

async fn reset_token_for<S, B, E>(
    state: &PrimaryAppState,
    app: &S,
    mailbox: &aster_forge_mail::testing::MemoryMailSender,
    email: &str,
) -> String
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/password/reset/request")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({ "email": email }))
        .to_request();
    let resp = test::call_service(app, req).await;
    assert_eq!(resp.status(), 200, "reset request should be accepted");
    common::flush_mail_outbox_with(state.writer_db(), &state.runtime_config, &state.mail_sender)
        .await;
    common::extract_token_from_mail_message(
        &mailbox.last_message().expect("reset mail should be sent"),
        "/reset-password#token=",
    )
    .expect("reset link should carry a token")
}

async fn confirm_reset<S, B, E>(app: &S, token: &str, new_password: &str) -> ServiceResponse<B>
where
    S: Service<actix_http::Request, Response = ServiceResponse<B>, Error = E>,
    B: MessageBody,
    E: std::fmt::Debug,
{
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/password/reset/confirm")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "token": token,
            "new_password": new_password
        }))
        .to_request();
    test::call_service(app, req).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures stamp credential rows with the current wall clock"
)]
async fn seed_assumed_credentials(state: &PrimaryAppState, user_id: i64) {
    let now = Utc::now();
    let credential_id = "assumed-reset-passkey".to_string();
    passkey::ActiveModel {
        user_id: Set(user_id),
        credential_id: Set(credential_id.clone()),
        user_handle: Set(uuid::Uuid::new_v4().to_string()),
        credential: Set(StoredPasskeyCredential(
            serde_json::json!({
                "cred_id": credential_id,
                "counter": 0,
                "transports": []
            })
            .to_string(),
        )),
        name: Set("Assumed reset passkey".to_string()),
        transports: Set(None),
        backup_eligible: Set(false),
        backed_up: Set(false),
        sign_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        last_used_at: Set(None),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("passkey fixture should insert");
    webdav_account::ActiveModel {
        user_id: Set(user_id),
        username: Set("assumed-webdav".to_string()),
        password_hash: Set("test-webdav-password-hash".to_string()),
        root_folder_id: Set(None),
        is_active: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .expect("WebDAV account fixture should insert");
    let provider = external_auth_provider_repo::create(
        state.writer_db(),
        crate::external_auth::oauth2::external_auth_provider_model(
            "assumed-reset-provider",
            "https://unused.invalid",
            true,
        ),
    )
    .await
    .expect("provider fixture should insert");
    external_auth::insert_forge_identity(
        state.writer_db(),
        user_id,
        provider.id,
        "https://idp.invalid",
        "assumed-reset-subject",
        Some("assumed@example.com"),
        None,
    )
    .await;
}

#[actix_web::test]
async fn assumed_account_reset_keeps_passkey_webdav_and_provider_credentials() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    let account =
        common::create_test_account(&state, "assumed", "assumed@example.com", "password123")
            .await
            .expect("assumed account");
    let before = state
        .account_store()
        .find_in(state.writer_db(), AccountId::new(account.id))
        .await
        .expect("account lookup")
        .expect("account exists");
    assert!(
        matches!(before.standing(), EmailStanding::Assumed),
        "the setup account starts assumed"
    );
    seed_assumed_credentials(&state, account.id).await;
    let app = create_test_app!(state.clone());

    let token = reset_token_for(&state, &app, &mailbox, "assumed@example.com").await;
    let resp = confirm_reset(&app, &token, "newsecret123").await;
    assert_eq!(resp.status(), 200, "assumed reset should succeed");

    let after = state
        .account_store()
        .find_in(state.writer_db(), AccountId::new(account.id))
        .await
        .expect("account lookup")
        .expect("account exists");
    assert!(matches!(after.standing(), EmailStanding::Proven { .. }));
    assert_eq!(
        passkey_repo::list_for_user(state.writer_db(), account.id)
            .await
            .expect("passkey lookup")
            .len(),
        1,
        "an assumed account's reset keeps its passkeys"
    );
    assert_eq!(
        webdav_account_repo::find_all_by_user(state.writer_db(), account.id)
            .await
            .expect("WebDAV account lookup")
            .len(),
        1,
        "an assumed account's reset keeps its WebDAV credentials"
    );
    assert_eq!(
        forge_external_auth_identities::Entity::find()
            .all(state.writer_db())
            .await
            .expect("identity lookup")
            .len(),
        1,
        "an assumed account's reset keeps its linked external identities"
    );
}

#[actix_web::test]
async fn required_password_change_ends_a_due_access_review() {
    let (state, mailbox) = common::setup_with_mailbox().await;
    common::configure_test_public_site_url(&state);
    let _admin =
        common::create_test_account(&state, "adminuser", "admin@example.com", "password123")
            .await
            .expect("admin account");
    let alice = common::create_test_account(&state, "alice", "alice@example.com", "password123")
        .await
        .expect("target account");
    let app = create_test_app!(state.clone());

    let token = reset_token_for(&state, &app, &mailbox, "alice@example.com").await;
    let resp = confirm_reset(&app, &token, "resetpass123").await;
    assert_eq!(resp.status(), 200, "reset should succeed");

    let (status, access, body) = login_response(&app, "alice", "resetpass123").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(access.is_none());
    assert_eq!(body["code"], "auth.access_review_pending");

    let (status, admin_access, _) = login_response(&app, "adminuser", "password123").await;
    assert_eq!(status, StatusCode::OK);
    let admin_access = admin_access.expect("admin access cookie");
    let req = test::TestRequest::patch()
        .uri(&format!("/api/v1/admin/users/{}", alice.id))
        .insert_header(("Cookie", common::access_cookie_header(&admin_access)))
        .insert_header(common::csrf_header_for(&admin_access))
        .set_json(serde_json::json!({ "must_change_password": true }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(
        resp.status(),
        200,
        "admin should require the password change"
    );
    let body: Value = test::read_body_json(resp).await;
    assert_eq!(body["data"]["must_change_password"], true);

    let account = state
        .account_store()
        .find_in(state.writer_db(), AccountId::new(alice.id))
        .await
        .expect("account lookup")
        .expect("account exists");
    assert!(
        !account.access_review_due(),
        "requiring a password change must end the due access review"
    );
    assert!(account.must_change_password());

    let (status, access, body) = login_response(&app, "alice", "resetpass123").await;
    assert_eq!(status, StatusCode::OK, "sign-in is open once review ended");
    assert_eq!(body["data"]["status"], "password_change_required");
    let access = access.expect("restricted access cookie");

    let req = test::TestRequest::put()
        .uri("/api/v1/auth/password")
        .insert_header(("Cookie", common::access_cookie_header(&access)))
        .insert_header(common::csrf_header_for(&access))
        .set_json(serde_json::json!({
            "current_password": "resetpass123",
            "new_password": "finalpass123"
        }))
        .to_request();
    let resp = test::call_service(&app, req).await;
    assert_eq!(resp.status(), 200, "forced password change should succeed");

    let (status, access, body) = login_response(&app, "alice", "finalpass123").await;
    assert_eq!(status, StatusCode::OK);
    assert!(access.is_some());
    assert_eq!(body["data"]["status"], "authenticated");
}
