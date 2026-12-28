//! WebDAV account update credential-cache tests.

use super::tests::{basic_request, build_auth_test_state, seed_webdav_account};
use crate::services::webdav::account;
use crate::services::workspace::scope::WorkspaceStorageScope;
use aster_forge_api::NullablePatch;

#[actix_web::test]
async fn account_update_keeps_cached_auth() {
    let state = build_auth_test_state().await;
    let (username, password, user_id, account_id, _) = seed_webdav_account(&state).await;
    super::authenticate_webdav(&basic_request(&username, &password), &state)
        .await
        .expect("basic auth should warm the cache");
    assert!(
        super::cache::load_auth(&state, &username, &password)
            .await
            .unwrap()
            .is_some()
    );

    account::update(
        &state,
        account_id,
        WorkspaceStorageScope::Personal { user_id },
        NullablePatch::Absent,
        None,
        Some(false),
    )
    .await
    .expect("account update should succeed");

    assert!(
        super::cache::load_auth(&state, &username, &password)
            .await
            .unwrap()
            .is_some(),
        "updating an account must keep its cached WebDAV credentials; authorization is reloaded per request"
    );
}
