//! Final authorization boundaries for credentials and streaming responses on Forge sessions.
#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "test code: a panic fails the test"
)]
use crate::common;
use actix_web::body::MessageBody as _;
use actix_web::test;
use aster_drive::{
    db::repository::{config_repo, user_repo},
    runtime::PrimaryAppState,
    services::auth::local,
    services::user::account::{UpdateUserInput, update},
};
use aster_forge_config::system::ConfigVisibility;
use std::{future::poll_fn, pin::Pin};

async fn set_must_change(state: &PrimaryAppState, user_id: i64, required: bool) {
    update(
        state,
        UpdateUserInput {
            id: user_id,
            email_verified: None,
            role: None,
            status: None,
            must_change_password: Some(required),
            storage_quota: None,
            policy_group_id: None,
        },
    )
    .await
    .expect("forced password change update");
}

async fn claims_for(state: &PrimaryAppState, user_id: i64) -> (local::Claims, String) {
    let user = user_repo::find_by_id(state.writer_db(), state.account_store(), user_id)
        .await
        .expect("user row");
    let (access, _) = local::issue_tokens_for_user(state.writer_db(), state, &user, None, None)
        .await
        .expect("test session");
    let mut claims =
        local::verify_token(&access, &state.config.auth.jwt_secret).expect("token verifies");
    claims.user_id = user_id;
    (claims, access)
}

#[actix_web::test]
async fn restricted_optional_identity_never_receives_authenticated_custom_config() {
    let state = common::setup().await;
    let account = common::create_test_account(
        &state,
        "optional-user",
        "optional@example.com",
        "password123",
    )
    .await
    .unwrap();
    config_repo::upsert_with_options(
        state.system_config(),
        "custom.member_hint",
        "members-only",
        Some(ConfigVisibility::Authenticated),
        None,
        None,
    )
    .await
    .unwrap();
    set_must_change(&state, account.id, true).await;
    let (claims, access) = claims_for(&state, account.id).await;
    assert!(claims.password_change);
    let app = create_test_app!(state.clone());
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/public/custom-config")
            .insert_header(("Authorization", format!("Bearer {access}")))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = test::read_body_json(response).await;
    assert!(body["data"]["entries"]["custom.member_hint"].is_null());

    set_must_change(&state, account.id, false).await;
    let (_claims, access) = claims_for(&state, account.id).await;
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/public/custom-config")
            .insert_header(("Authorization", format!("Bearer {access}")))
            .to_request(),
    )
    .await;
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(
        body["data"]["entries"]["custom.member_hint"],
        "members-only"
    );
}

#[actix_web::test]
async fn password_change_rejects_revoked_generation_and_revoked_session() {
    for revoke_all in [true, false] {
        let state = common::setup().await;
        let account = common::create_test_account(
            &state,
            "password-user",
            "password@example.com",
            "password123",
        )
        .await
        .unwrap();
        let (claims, access) = claims_for(&state, account.id).await;
        match revoke_all {
            true => {
                local::revoke_user_sessions(&state, account.id)
                    .await
                    .unwrap();
            }
            false => {
                local::revoke_auth_session(&state, account.id, &claims.sid, None)
                    .await
                    .unwrap();
            }
        }
        let app = create_test_app!(state.clone());
        assert_service_status!(
            app,
            test::TestRequest::put()
                .uri("/api/v1/auth/password")
                .insert_header(("Authorization", format!("Bearer {access}")))
                .set_json(serde_json::json!({
                    "current_password": "password123",
                    "new_password": "new-password-123"
                }))
                .to_request(),
            401
        );
        // The original password still signs in after a rejected change.
        assert!(
            local::login(&state, "password-user", "password123", None, None)
                .await
                .is_ok()
        );
    }
}

#[actix_web::test]
async fn concurrent_password_change_race_has_one_winner() {
    let state = common::setup_with_pool_size(4).await;
    let account = common::create_test_account(
        &state,
        "change-race",
        "change-race@example.com",
        "password123",
    )
    .await
    .unwrap();
    let (_claims, access) = claims_for(&state, account.id).await;
    let app = create_test_app!(state.clone());
    let change = |new_password: &'static str| {
        let req = test::TestRequest::put()
            .uri("/api/v1/auth/password")
            .insert_header(("Authorization", format!("Bearer {access}")))
            .set_json(serde_json::json!({
                "current_password": "password123",
                "new_password": new_password
            }))
            .to_request();
        test::call_service(&app, req)
    };
    let (first, second) = tokio::join!(
        change("first-new-password-123"),
        change("second-new-password-123"),
    );
    let first_ok = first.status().is_success();
    let second_ok = second.status().is_success();
    assert_ne!(first_ok, second_ok);
    let expected = if first_ok {
        "first-new-password-123"
    } else {
        "second-new-password-123"
    };
    assert!(
        local::login(&state, "change-race", expected, None, None)
            .await
            .is_ok()
    );
}

#[actix_web::test]
async fn established_storage_stream_closes_at_access_expiry() {
    let state = common::setup().await;
    let account =
        common::create_test_account(&state, "stream-user", "stream@example.com", "password123")
            .await
            .unwrap();
    let (_claims, access) = claims_for(&state, account.id).await;
    let app = create_test_app!(state.clone());
    let response = test::call_service(
        &app,
        test::TestRequest::get()
            .uri("/api/v1/auth/events/storage")
            .insert_header(("Authorization", format!("Bearer {access}")))
            .to_request(),
    )
    .await;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body();
    assert!(
        poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .unwrap()
            .is_ok()
    );
    tokio::time::pause();
    let ttl = aster_drive::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(
        state.runtime_config(),
    )
    .access_token_ttl_secs;
    tokio::time::advance(std::time::Duration::from_secs(ttl + 1)).await;
    aster_drive::services::events::storage_change::publish(
        &state,
        aster_drive::services::events::storage_change::StorageChangeEvent::sync_required(),
    );
    assert!(
        poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .is_none()
    );
    tokio::time::resume();
}
