use actix_web::test::TestRequest;
use aster_drive_model::entities::user;
use aster_drive_model::types::{UserRole, UserStatus};
use aster_forge_utils::time::{SystemClock, TimeSource as _};
use sea_orm::{ActiveModelTrait, Set};

use super::{REFRESH_COOKIE, refresh_cookie_jti};

fn with_refresh_cookie(token: &str) -> actix_web::HttpRequest {
    TestRequest::default()
        .insert_header(("Cookie", format!("{REFRESH_COOKIE}={token}")))
        .to_http_request()
}

/// Logout and session revocation must know whether the caller's own session is the one they end:
/// a missing or invalid refresh cookie is "no current session", but a database failure while
/// resolving a valid one is an error, never a silent `None`.
#[tokio::test]
async fn refresh_cookie_jti_reports_a_database_failure_instead_of_no_session() {
    let state = crate::runtime::tasks::test_support::setup_primary_state()
        .await
        .get_ref()
        .clone();
    let now = SystemClock.now();
    let account = user::ActiveModel {
        username: Set("jti-owner".to_string()),
        email: Set("jti-owner@example.com".to_string()),
        password_hash: Set("unused".to_string()),
        role: Set(UserRole::User),
        status: Set(UserStatus::Active),
        must_change_password: Set(false),
        session_version: Set(1),
        storage_used: Set(0),
        storage_quota: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .unwrap();
    let (access, refresh) = crate::services::auth::local::issue_tokens_for_user(
        state.writer_db(),
        &state,
        &account,
        None,
        None,
    )
    .await
    .unwrap();

    let no_cookie = TestRequest::default().to_http_request();
    assert_eq!(refresh_cookie_jti(&state, &no_cookie).await.unwrap(), None);
    assert_eq!(
        refresh_cookie_jti(&state, &with_refresh_cookie("not-a-token"))
            .await
            .unwrap(),
        None
    );
    // An access token in the refresh cookie names no refresh session.
    assert_eq!(
        refresh_cookie_jti(&state, &with_refresh_cookie(&access))
            .await
            .unwrap(),
        None
    );
    let request = with_refresh_cookie(&refresh);
    assert!(
        refresh_cookie_jti(&state, &request)
            .await
            .unwrap()
            .is_some()
    );

    state.writer_db().close_by_ref().await.unwrap();
    assert!(
        refresh_cookie_jti(&state, &request).await.is_err(),
        "a database failure must not read as no current session"
    );
}
