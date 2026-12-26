//! Forge adapter regressions with the real Drive writer transaction, schema, and HTTP router.
use crate::common;

use actix_web::test;
use aster_drive::{
    db::repository::{auth_session_repo, user_repo},
    runtime::PrimaryAppState,
    services::auth::local,
};
use aster_drive_model::entities::auth_session;
use aster_drive_model::types::{AuditAction, TokenType, UserStatus};
use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{AuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery};
use aster_forge_cache::{CacheBackend, CacheExt};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, IntoActiveModel, PaginatorTrait,
    QueryFilter, Set,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Rejects reads/deletes of the obsolete auth cache namespace; new authorization must not touch it.
/// Every other backend operation forwards to the inner cache, so the decorator is transparent.
struct UnavailableLegacyAuthCache {
    inner: Arc<dyn CacheBackend>,
    accesses: AtomicUsize,
}

#[async_trait::async_trait]
impl CacheBackend for UnavailableLegacyAuthCache {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn scope(&self) -> aster_forge_cache::CacheScope {
        self.inner.scope()
    }

    async fn health_check(&self) -> aster_forge_cache::Result<()> {
        self.inner.health_check().await
    }

    async fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        if key.starts_with("auth_snapshot:") {
            self.accesses.fetch_add(1, Ordering::SeqCst);
            None
        } else {
            self.inner.get_bytes(key).await
        }
    }

    async fn take_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.inner.take_bytes(key).await
    }

    async fn set_bytes(&self, key: &str, value: Vec<u8>, ttl_secs: Option<u64>) {
        self.inner.set_bytes(key, value, ttl_secs).await;
    }

    async fn set_bytes_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::SetIfAbsent {
        self.inner.set_bytes_if_absent(key, value, ttl_secs).await
    }

    async fn increment(&self, key: &str, delta: u64, ttl_secs: Option<u64>) -> Option<u64> {
        self.inner.increment(key, delta, ttl_secs).await
    }

    async fn check_gcra_support(
        &self,
        eviction: aster_forge_cache::RedisEvictionPolicy,
    ) -> std::result::Result<(), aster_forge_cache::GcraStartupError> {
        self.inner.check_gcra_support(eviction).await
    }

    async fn gcra_acquire(
        &self,
        ready: &aster_forge_cache::GcraReady,
        key: &str,
        limit: aster_forge_cache::GcraLimit,
        clock: &dyn aster_forge_utils::time::TimeSource,
        fallback: aster_forge_cache::GcraFallback,
    ) -> std::result::Result<aster_forge_cache::GcraOutcome, aster_forge_cache::GcraError> {
        self.inner
            .gcra_acquire(ready, key, limit, clock, fallback)
            .await
    }

    async fn delete(&self, key: &str) {
        if key.starts_with("auth_snapshot:") {
            self.accesses.fetch_add(1, Ordering::SeqCst);
        } else {
            self.inner.delete(key).await;
        }
    }

    async fn lookup_in_group(
        &self,
        group: &aster_forge_cache::CacheGroup,
        leaf: &str,
    ) -> aster_forge_cache::GroupLookup {
        self.inner.lookup_in_group(group, leaf).await
    }

    async fn fill_in_group(
        &self,
        fill: aster_forge_cache::GroupFill,
        value: Vec<u8>,
        ttl_secs: Option<u64>,
    ) -> aster_forge_cache::FillOutcome {
        self.inner.fill_in_group(fill, value, ttl_secs).await
    }

    async fn delete_in_group(&self, group: &aster_forge_cache::CacheGroup, leaves: &[&str]) {
        self.inner.delete_in_group(group, leaves).await;
    }

    async fn invalidate_group(&self, group: &aster_forge_cache::CacheGroup) {
        self.inner.invalidate_group(group).await;
    }
}

/// Creates an isolated writer/cache/router fixture and one committed browser session.
async fn fixture() -> (PrimaryAppState, String, String, i64) {
    let state = common::setup_with_memory_cache().await;
    let admin = local::setup(&state, "forge-user", "forge@example.com", "password123")
        .await
        .unwrap();
    let (access, refresh) = local::issue_tokens_for_session(
        &state,
        admin.id,
        admin.session_version,
        Some("127.0.0.1"),
        Some("browser"),
    )
    .await
    .unwrap();
    common::seed_csrf_token(&access);
    common::seed_csrf_token(&refresh);
    (state, access, refresh, admin.id)
}

/// Inspects tokens with the product verifier and checks the expected credential purpose.
fn claims(state: &PrimaryAppState, token: &str, kind: TokenType) -> local::Claims {
    let claims = local::verify_token(token, &state.config.auth.jwt_secret).unwrap();
    assert_eq!(claims.token_type, kind);
    claims
}

/// Reuses the fixture's explicit browser fingerprint for deterministic stale classification.
async fn refresh(
    state: &PrimaryAppState,
    token: &str,
) -> aster_drive::errors::Result<(String, String)> {
    local::refresh_tokens(state, token, Some("127.0.0.1"), Some("browser")).await
}

/// Persisted reuse-audit rows for an account, newest first, read through the Forge audit store.
async fn reuse_audit_entries(state: &PrimaryAppState, id: i64) -> Vec<AuditLogEntry> {
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
        let page = state
            .audit_store
            .find_with_filters_cursor(AuditLogQuery {
                filter: AuditLogFilter {
                    user_id: Some(id),
                    action: Some(AuditAction::UserRefreshTokenReuseDetected.as_str()),
                    ..AuditLogFilter::default()
                },
                order: AuditLogOrder {
                    key: aster_forge_audit::AuditLogSortKey::Id,
                    direction: SortOrder::Desc,
                },
                limit: PageLimit::new(200, 200),
                cursor: cursor.as_ref(),
            })
            .await
            .unwrap();
        entries.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    entries
}

/// Counts the security facts persisted by the same transaction as reuse revocation.
async fn audit_count(state: &PrimaryAppState, id: i64) -> u64 {
    u64::try_from(reuse_audit_entries(state, id).await.len()).unwrap()
}

/// Re-signs modified claims with the state's real auth secret.
fn sign_claims(state: &PrimaryAppState, claims: &local::Claims) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        claims,
        &jsonwebtoken::EncodingKey::from_secret(state.config.auth.jwt_secret.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// Verifies the actual refresh route returns only committed, session-bound credentials and
/// preserves Drive's cookie paths and CSRF transport contract.
#[actix_web::test]
async fn refresh_router_keeps_runtime_ttls_session_binding_cookie_and_csrf_contract() {
    let (state, _, refresh_token, _) = fixture().await;
    let app = create_test_app!(state.clone());
    let original = claims(&state, &refresh_token, TokenType::Refresh);
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/refresh")
        .insert_header(("Cookie", common::refresh_cookie_header(&refresh_token)))
        .insert_header(common::csrf_header_for(&refresh_token))
        .insert_header(("User-Agent", "browser"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let response = test::call_service(&app, req).await;
    assert_eq!(response.status(), 200);
    let access = common::extract_cookie(&response, "aster_access").unwrap();
    let rotated = common::extract_cookie(&response, "aster_refresh").unwrap();
    let next_access = claims(&state, &access, TokenType::Access);
    let next_refresh = claims(&state, &rotated, TokenType::Refresh);
    assert_eq!(next_access.exp - next_access.iat, 900);
    assert_eq!(next_refresh.exp - next_refresh.iat, 604800);
    assert_eq!(next_access.sid, original.sid);
    assert_eq!(next_refresh.sid, original.sid);
    assert!(original.jti.is_some());
    assert!(next_refresh.jti.is_some());
    assert_ne!(next_refresh.jti, original.jti);
    for cookie in response.response().cookies() {
        if matches!(cookie.name(), "aster_access" | "aster_refresh") {
            assert!(cookie.http_only().unwrap());
        }
        if cookie.name() == "aster_refresh" {
            assert_eq!(cookie.path(), Some("/api/v1/auth"));
        }
    }
    assert!(common::extract_cookie(&response, "aster_csrf").is_some());
}

/// A TTL reload changes newly issued expiry while keeping the instance signing resources.
#[actix_web::test]
async fn runtime_ttl_reload_changes_issuance_without_replacing_the_instance_resources() {
    let (state, _, token, _) = fixture().await;
    for (key, value) in [
        (
            aster_drive::config::auth_runtime::AUTH_ACCESS_TOKEN_TTL_SECS_KEY,
            "123",
        ),
        (
            aster_drive::config::auth_runtime::AUTH_REFRESH_TOKEN_TTL_SECS_KEY,
            "4567",
        ),
    ] {
        state
            .runtime_config
            .apply(common::system_config_model(key, value));
    }
    let (access, rotated) = refresh(&state, &token).await.unwrap();
    let a = claims(&state, &access, TokenType::Access);
    let r = claims(&state, &rotated, TokenType::Refresh);
    assert_eq!(a.exp - a.iat, 123);
    assert_eq!(r.exp - r.iat, 4567);
}

/// A stale retry is always rejected without side effects; replay after another rotation is
/// still distinguishable and must commit the required security revocation.
#[actix_web::test]
async fn stale_retry_has_no_mutation_or_audit_and_older_replay_remains_identifiable() {
    let (state, _, token, id) = fixture().await;
    let (_, next) = refresh(&state, &token).await.unwrap();
    assert_eq!(refresh(&state, &token).await.unwrap_err().code(), "E019");
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
    assert_eq!(audit_count(&state, id).await, 0);
    refresh(&state, &next).await.unwrap();
    assert_eq!(refresh(&state, &token).await.unwrap_err().code(), "E062");
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        2
    );
    assert_eq!(audit_count(&state, id).await, 1);
    assert!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Missing request metadata cannot erase persisted hints or manufacture matching-client proof.
#[actix_web::test]
async fn missing_client_metadata_is_preserved_but_never_substituted_as_replay_evidence() {
    for (ip, ua, expected_ip, expected_ua) in [
        (None, None, "127.0.0.1", "browser"),
        (Some("127.0.0.2"), None, "127.0.0.2", "browser"),
        (None, Some("new-browser"), "127.0.0.1", "new-browser"),
    ] {
        let (state, _, token, id) = fixture().await;
        let sid = claims(&state, &token, TokenType::Refresh).sid;
        local::refresh_tokens(&state, &token, ip, ua).await.unwrap();
        let stored = auth_session_repo::find_by_id_for_user(state.writer_db(), id, &sid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.ip_address.as_deref(), Some(expected_ip));
        assert_eq!(stored.user_agent.as_deref(), Some(expected_ua));
        // Stored metadata is display/history data; a request with no evidence is still reuse.
        assert_eq!(
            local::refresh_tokens(&state, &token, None, None)
                .await
                .unwrap_err()
                .code(),
            "E062"
        );
        assert_eq!(audit_count(&state, id).await, 1);
    }
}

/// Exercises each SQL predicate independently and guards timestamp precision against moving
/// last_seen backwards when JWT timestamps have only whole-second precision.
#[actix_web::test]
async fn database_cas_checks_every_fence_and_keeps_subsecond_last_seen_monotonic() {
    for case in 0..6 {
        let (state, _, token, id) = fixture().await;
        let wire = claims(&state, &token, TokenType::Refresh);
        let mut stored = auth_session_repo::find_by_id_for_user(state.writer_db(), id, &wire.sid)
            .await
            .unwrap()
            .unwrap();
        let now = chrono::Utc::now();
        if case == 3 || case == 4 {
            let mut active = stored.into_active_model();
            if case == 3 {
                active.revoked_at = Set(Some(now));
            } else {
                active.refresh_expires_at = Set(now);
            }
            stored = active.update(state.writer_db()).await.unwrap();
        }
        let rotation = auth_session_repo::RefreshRotation {
            user_id: if case == 0 { id + 1 } else { id },
            session_id: if case == 1 {
                "foreign-session"
            } else {
                wire.sid.as_str()
            },
            current_refresh_jti: if case == 2 {
                "foreign-jti"
            } else {
                wire.jti.as_deref().unwrap()
            },
            next_refresh_jti: "candidate-cas-identity",
            refresh_expires_at: now + chrono::Duration::hours(1),
            ip_address: None,
            user_agent: None,
            // Force the same precision boundary without sleeps or racing the wall clock.
            last_seen_at: if case == 5 {
                chrono::DateTime::from_timestamp(stored.last_seen_at.timestamp(), 0).unwrap()
            } else {
                now
            },
        };
        assert_eq!(
            auth_session_repo::rotate_refresh_fenced(state.writer_db(), rotation)
                .await
                .unwrap(),
            case == 5
        );
        let after = auth_session_repo::find_by_id_for_user(state.writer_db(), id, &wire.sid)
            .await
            .unwrap()
            .unwrap();
        if case == 5 {
            assert_eq!(after.last_seen_at, stored.last_seen_at);
            assert!(after.last_seen_at >= after.created_at);
            assert_eq!(after.current_refresh_jti, "candidate-cas-identity");
        } else {
            assert_eq!(after, stored);
        }
    }
}

/// Exhausted generations fail closed; reuse must not partially purge sessions or write audit.
#[actix_web::test]
async fn exhausted_account_generation_fails_without_partial_reuse_effects() {
    let (state, _, _, id) = fixture().await;
    let mut user = user_repo::find_by_id(state.writer_db(), id)
        .await
        .unwrap()
        .into_active_model();
    user.session_version = Set(i64::MAX);
    user.update(state.writer_db()).await.unwrap();
    let (access, token) =
        local::issue_tokens_for_session(&state, id, i64::MAX, Some("127.0.0.1"), Some("browser"))
            .await
            .unwrap();
    refresh(&state, &token).await.unwrap();
    let before = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    assert!(matches!(
        local::refresh_tokens(&state, &token, None, None).await,
        Err(aster_drive::errors::AsterError::InternalError(_))
    ));
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        i64::MAX
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(audit_count(&state, id).await, 0);
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
}

/// Overflow refusal applies to password and explicit revoke paths, preserving their old state.
#[actix_web::test]
async fn exhausted_generation_rejects_account_revoke_and_password_changes_atomically() {
    let (state, _, _, id) = fixture().await;
    let mut user = user_repo::find_by_id(state.writer_db(), id)
        .await
        .unwrap()
        .into_active_model();
    user.session_version = Set(i64::MAX);
    let original = user.update(state.writer_db()).await.unwrap();
    let sessions = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    assert!(matches!(
        local::revoke_user_sessions(&state, id).await,
        Err(aster_drive::errors::AsterError::InternalError(_))
    ));
    assert!(matches!(
        local::set_password(&state, id, "replacement-password123").await,
        Err(aster_drive::errors::AsterError::InternalError(_))
    ));
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id).await.unwrap(),
        original
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        sessions
    );
}

/// Competing revocations use an atomic SQL increment, so neither overwrites the other epoch.
#[actix_web::test]
async fn concurrent_account_revoke_and_refresh_reuse_never_lose_generation_updates() {
    let (state, access, token, id) = fixture().await;
    refresh(&state, &token).await.unwrap();
    let (revoke, replay) = tokio::join!(
        local::revoke_user_sessions(&state, id),
        local::refresh_tokens(&state, &token, None, None)
    );
    let updated = revoke.unwrap();
    assert_eq!(updated.id, id);
    let code = replay.unwrap_err().code();
    assert!(matches!(code, "E012" | "E062"));
    let version = user_repo::find_by_id(state.writer_db(), id)
        .await
        .unwrap()
        .session_version;
    assert_eq!(version, if code == "E062" { 3 } else { 2 });
    assert_eq!(audit_count(&state, id).await, u64::from(code == "E062"));
    assert!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
}

/// A legacy cache write arriving after commit cannot restore JWT/WOPI authorization.
#[actix_web::test]
async fn committed_reuse_invalidates_access_even_if_an_old_cache_fill_arrives_late() {
    let (state, access, token, id) = fixture().await;
    let stale = local::get_current_auth_snapshot(&state, id).await.unwrap();
    refresh(&state, &token).await.unwrap();
    assert_eq!(
        local::refresh_tokens(&state, &token, Some("127.0.0.1"), Some("different-browser"))
            .await
            .unwrap_err()
            .code(),
        "E062"
    );
    state
        .cache
        .set(&format!("auth_snapshot:{id}"), &stale, Some(60))
        .await;
    // WOPI validity and product permission checks share this authoritative read, so the old
    // presentation snapshot cannot restore their generation or administrator authorization.
    assert_eq!(
        local::get_current_auth_snapshot(&state, id)
            .await
            .unwrap()
            .session_version,
        stale.session_version + 1,
    );
    assert_eq!(
        local::authenticate_access_token(&state, &access)
            .await
            .unwrap_err()
            .code(),
        "E012"
    );
    let record = reuse_audit_entries(&state, id)
        .await
        .into_iter()
        .next()
        .expect("reuse audit row should exist");
    let old_jti = claims(&state, &token, TokenType::Refresh).jti.unwrap();
    let details = record.details.expect("reuse audit details should exist");
    assert!(!details.contains(old_jti.as_str()));
    assert!(!details.contains(&token));
}

/// Exercises an already-open router stream, including a deliberately late cache fill, so the
/// regression cannot pass merely because the request's initial JWT guard reads the writer.
#[actix_web::test]
async fn storage_event_stream_rejects_stale_cache_after_live_account_security_changes() {
    use actix_web::body::MessageBody;
    use aster_drive::services::events::storage_change::{self, StorageChangeEvent};
    use std::{future::poll_fn, pin::Pin, time::Duration};

    for change in ["revoke", "disable", "require_password_change"] {
        let (state, access, _, id) = fixture().await;
        let stale = local::get_current_auth_snapshot(&state, id).await.unwrap();
        let app = create_test_app!(state.clone());
        let request = test::TestRequest::get()
            .uri("/api/v1/auth/events/storage")
            .insert_header(("Cookie", common::access_cookie_header(&access)))
            .to_request();
        let response = test::call_service(&app, request).await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        // Start the stream and consume the interval's immediate first heartbeat. Subsequent
        // revalidation is driven by the explicit broadcast below; there is no wall-clock sleep.
        let first = tokio::time::timeout(
            Duration::from_secs(2),
            poll_fn(|cx| Pin::new(&mut body).poll_next(cx)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(first.as_ref(), b": keep-alive\n\n");

        if change == "revoke" {
            local::revoke_user_sessions(&state, id).await.unwrap();
        } else {
            let mut user = user_repo::find_by_id(state.writer_db(), id)
                .await
                .unwrap()
                .into_active_model();
            if change == "disable" {
                user.status = Set(UserStatus::Disabled);
            } else {
                user.must_change_password = Set(true);
            }
            user.update(state.writer_db()).await.unwrap();
        }
        state
            .cache
            .set(&format!("auth_snapshot:{id}"), &stale, Some(60))
            .await;
        assert_eq!(
            state
                .cache
                .get::<local::AuthSnapshot>(&format!("auth_snapshot:{id}"))
                .await
                .unwrap(),
            stale
        );
        storage_change::publish(&state, StorageChangeEvent::sync_required());
        let next = tokio::time::timeout(
            Duration::from_secs(2),
            poll_fn(|cx| Pin::new(&mut body).poll_next(cx)),
        )
        .await
        .expect("security change must close SSE before emitting the queued event");
        assert!(
            next.is_none(),
            "stale cache must not authorize {change}: {next:?}"
        );
    }
}

/// Makes the retired cache namespace unavailable and proves refresh/revocation/authentication
/// do not read or invalidate it, while stale data may remain harmlessly in the cache backend.
#[actix_web::test]
async fn refresh_and_authorization_never_touch_the_obsolete_auth_cache() {
    let (mut state, access, token, id) = fixture().await;
    let old = local::get_current_auth_snapshot(&state, id).await.unwrap();
    let key = format!("auth_snapshot:{id}");
    state.cache.set(&key, &old, Some(60)).await;
    let cache = Arc::new(UnavailableLegacyAuthCache {
        inner: state.cache.clone(),
        accesses: AtomicUsize::new(0),
    });
    state.cache = cache.clone();
    refresh(&state, &token).await.unwrap();
    assert_eq!(
        local::refresh_tokens(&state, &token, None, None)
            .await
            .unwrap_err()
            .code(),
        "E062"
    );
    assert_eq!(cache.accesses.load(Ordering::SeqCst), 0);
    assert_eq!(
        cache
            .inner
            .get::<local::AuthSnapshot>(&key)
            .await
            .unwrap()
            .session_version,
        old.session_version
    );
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        old.session_version + 1
    );
    assert_eq!(audit_count(&state, id).await, 1);
    assert_eq!(cache.accesses.load(Ordering::SeqCst), 0);
    assert!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Disabled and restricted accounts are checked before replay side effects are considered.
#[actix_web::test]
async fn current_account_and_restriction_checks_also_apply_to_replayed_tokens() {
    for disabled in [false, true] {
        let (state, _, token, id) = fixture().await;
        refresh(&state, &token).await.unwrap();
        let mut account = user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .into_active_model();
        if disabled {
            account.status = Set(UserStatus::Disabled);
        } else {
            account.must_change_password = Set(true);
        }
        account.update(state.writer_db()).await.unwrap();
        let error = refresh(&state, &token).await.unwrap_err();
        assert!(matches!(
            error,
            aster_drive::errors::AsterError::AuthForbidden(_)
        ));
        assert_eq!(audit_count(&state, id).await, 0);
        assert_eq!(
            user_repo::find_by_id(state.writer_db(), id)
                .await
                .unwrap()
                .session_version,
            1
        );
    }
}

/// Both initial issuance and refresh use the effective password-login policy, rather than
/// interpreting the stored must-change flag as an unconditional restriction.
#[actix_web::test]
async fn password_login_toggle_keeps_the_current_password_change_policy() {
    let (state, access, token, id) = fixture().await;
    let mut account = user_repo::find_by_id(state.writer_db(), id)
        .await
        .unwrap()
        .into_active_model();
    account.must_change_password = Set(true);
    account.update(state.writer_db()).await.unwrap();
    let mut toggle = aster_drive::db::repository::config_repo::find_by_key(
        state.system_config(),
        aster_drive::config::auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
    )
    .await
    .unwrap()
    .unwrap();
    toggle.value = "false".to_string();
    state.runtime_config.apply(toggle.clone());
    let account = user_repo::find_by_id(state.writer_db(), id).await.unwrap();
    let (issued, _) = local::issue_tokens_for_user(state.writer_db(), &state, &account, None, None)
        .await
        .unwrap();
    assert!(!claims(&state, &issued, TokenType::Access).password_change);
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
    let (_, rotated) = refresh(&state, &token).await.unwrap();
    assert!(!claims(&state, &rotated, TokenType::Refresh).password_change);
    toggle.value = "true".to_string();
    state.runtime_config.apply(toggle);
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
    assert!(matches!(
        refresh(&state, &rotated).await,
        Err(aster_drive::errors::AsterError::AuthForbidden(_))
    ));
    assert_eq!(audit_count(&state, id).await, 0);
}

/// Correctly signed credentials with foreign ownership or expired persistence cannot mutate
/// the victim account or rotate an unrelated session.
#[actix_web::test]
async fn foreign_account_session_and_expired_persistence_do_not_rotate_or_revoke() {
    let (state, _, token, id) = fixture().await;
    let mut wire = claims(&state, &token, TokenType::Refresh);
    wire.sid = "another-session".to_string();
    let foreign = sign_claims(&state, &wire);
    assert_eq!(refresh(&state, &foreign).await.unwrap_err().code(), "E012");
    let mut wire = claims(&state, &token, TokenType::Refresh);
    wire.sub = "9999999".to_string();
    let foreign = sign_claims(&state, &wire);
    assert_eq!(refresh(&state, &foreign).await.unwrap_err().code(), "E012");
    let wire = claims(&state, &token, TokenType::Refresh);
    let mut session = auth_session_repo::find_by_id_for_user(state.writer_db(), id, &wire.sid)
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    session.refresh_expires_at = Set(chrono::Utc::now() - chrono::Duration::seconds(1));
    session.update(state.writer_db()).await.unwrap();
    assert!(matches!(
        refresh(&state, &token).await,
        Err(aster_drive::errors::AsterError::AuthTokenExpired(_))
    ));
    assert_eq!(audit_count(&state, id).await, 0);
}

/// Documents Drive's chosen single-session boundary: refresh stops immediately, while already
/// issued access credentials are rejected immediately against the persisted session tombstone.
#[actix_web::test]
async fn revoked_session_rejects_access_and_refresh_immediately() {
    let (state, access, token, id) = fixture().await;
    let wire = claims(&state, &token, TokenType::Refresh);
    local::revoke_auth_session(&state, id, wire.sid.as_str(), wire.jti.as_deref())
        .await
        .unwrap();
    assert_eq!(refresh(&state, &token).await.unwrap_err().code(), "E012");
    // The writer session tombstone invalidates this access token without affecting other devices.
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
}

/// Independent in-memory coordinators still have one SQL winner; the loser gets no tokens.
#[actix_web::test]
async fn independent_instance_coordinators_have_one_real_database_cas_winner() {
    let (state, _, token, id) = fixture().await;
    let mut other = state.clone();
    other.runtime_config = Arc::new(aster_drive::config::RuntimeConfig::new());
    let (one, two) = tokio::join!(refresh(&state, &token), refresh(&other, &token));
    assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);
    let loser = one.as_ref().err().or_else(|| two.as_ref().err()).unwrap();
    assert_eq!(loser.code(), "E019");
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
}

/// Independent runtime instances keep working after one instance refreshes.
#[actix_web::test]
async fn isolated_runtime_instances_keep_working() {
    let (state, _, token, _) = fixture().await;
    let (other, _, other_token, _) = fixture().await;
    assert!(refresh(&state, &token).await.is_ok());
    assert!(refresh(&other, &other_token).await.is_ok());
}

// SQLite failure injection exercises actual product rollback; Forge's portable tests inject
// begin/CAS/revoke/audit/commit failures without backend-specific sleep or global hooks.
/// A required security-audit insert failure rolls back generation and purge writes together.
#[actix_web::test]
async fn sqlite_audit_failure_rolls_back_reuse_version_and_session_purge() {
    let (state, access, token, id) = fixture().await;
    if state.writer_db().get_database_backend() != sea_orm::DbBackend::Sqlite {
        return;
    }
    refresh(&state, &token).await.unwrap();
    state.writer_db().execute_unprepared("CREATE TRIGGER fail_security_audit BEFORE INSERT ON aster_forge_audit_logs BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END;").await.unwrap();
    let error = local::refresh_tokens(&state, &token, None, None)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "E002");
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
}

/// A deferred constraint fails COMMIT after the writes, proving rejection cannot escape before
/// the security transaction is durably complete.
#[actix_web::test]
async fn sqlite_commit_failure_rolls_back_completed_reuse_writes_and_preserves_access() {
    let (state, access, token, id) = fixture().await;
    if state.writer_db().get_database_backend() != sea_orm::DbBackend::Sqlite {
        return;
    }
    refresh(&state, &token).await.unwrap();
    let sessions = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    state
        .writer_db()
        .execute_unprepared("PRAGMA foreign_keys=ON;")
        .await
        .unwrap();
    state.writer_db().execute_unprepared(
        "CREATE TABLE deferred_auth_failure (user_id INTEGER REFERENCES aster_forge_auth_accounts(id) DEFERRABLE INITIALLY DEFERRED);"
    ).await.unwrap();
    // The audit insert succeeds. Only COMMIT checks this deliberately invalid deferred reference.
    state.writer_db().execute_unprepared(
        "CREATE TRIGGER fail_security_commit AFTER INSERT ON aster_forge_audit_logs BEGIN INSERT INTO deferred_auth_failure VALUES (-1); END;"
    ).await.unwrap();
    assert_eq!(
        local::refresh_tokens(&state, &token, None, None)
            .await
            .unwrap_err()
            .code(),
        "E002"
    );
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        sessions
    );
    assert_eq!(audit_count(&state, id).await, 0);
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
}

/// A real SQL update failure keeps the old JTI usable and sends no uncommitted cookies.
#[actix_web::test]
async fn sqlite_cas_failure_preserves_old_credential_and_returns_no_replacement_cookies() {
    let (state, _, token, id) = fixture().await;
    if state.writer_db().get_database_backend() != sea_orm::DbBackend::Sqlite {
        return;
    }
    let original = claims(&state, &token, TokenType::Refresh).jti.unwrap();
    state.writer_db().execute_unprepared("CREATE TRIGGER fail_refresh_cas BEFORE UPDATE OF current_refresh_jti ON auth_sessions BEGIN SELECT RAISE(ABORT, 'injected CAS failure'); END;").await.unwrap();
    let app = create_test_app!(state.clone());
    let req = test::TestRequest::post()
        .uri("/api/v1/auth/refresh")
        .insert_header(("Cookie", common::refresh_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let response = test::call_service(&app, req).await;
    assert_eq!(response.status(), 500);
    assert!(common::extract_cookie(&response, "aster_access").is_none());
    assert!(common::extract_cookie(&response, "aster_refresh").is_none());
    let session = auth_session::Entity::find()
        .filter(auth_session::Column::UserId.eq(id))
        .one(state.writer_db())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.current_refresh_jti, original.as_str());
    assert!(session.previous_refresh_jti.is_none());
}

/// Logout targets a stable signed session, including a refresh credential whose response lost
/// the race with rotation. Delayed access/refresh cookies cannot resurrect that session.
#[actix_web::test]
async fn logout_revokes_rotated_session_and_delayed_access_without_affecting_other_devices() {
    let (state, access, original, id) = fixture().await;
    let (late_access, successor) = refresh(&state, &original).await.unwrap();
    let (other_access, other_refresh) = local::issue_tokens_for_session(&state, id, 1, None, None)
        .await
        .unwrap();
    let before = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    for rejected in [&access, "not-a-jwt"] {
        assert!(!local::revoke_refresh_token(&state, rejected).await.unwrap());
        assert_eq!(
            auth_session_repo::list_active_for_user(state.writer_db(), id)
                .await
                .unwrap(),
            before
        );
    }
    assert!(
        local::revoke_refresh_token(&state, &original)
            .await
            .unwrap(),
        "pre-rotation logout must revoke the same stable session"
    );
    assert!(
        !local::revoke_refresh_token(&state, &successor)
            .await
            .unwrap()
    );
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
    assert!(
        local::authenticate_access_token(&state, &late_access)
            .await
            .is_err()
    );
    assert_eq!(
        refresh(&state, &successor).await.unwrap_err().code(),
        "E012"
    );
    assert!(
        local::authenticate_access_token(&state, &other_access)
            .await
            .is_ok()
    );
    assert!(refresh(&state, &other_refresh).await.is_ok());
    assert_eq!(audit_count(&state, id).await, 0);
}

/// Missing, foreign and revoked current-session identities must roll back the entire request.
/// In particular, knowing another account's refresh JTI must not revoke either account's devices.
#[actix_web::test]
async fn revoke_other_sessions_rejects_unowned_missing_and_revoked_current_identities() {
    use aster_drive::errors::AsterError;

    let (state, _, current, id) = fixture().await;
    let other = local::create_user_by_admin(
        &state,
        "other-user",
        "other@example.com",
        "password123",
        false,
    )
    .await
    .unwrap();
    let (_, foreign) = local::issue_tokens_for_session(&state, other.id, 1, None, None)
        .await
        .unwrap();
    let foreign_jti = claims(&state, &foreign, TokenType::Refresh).jti.unwrap();
    let before = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    let foreign_before = auth_session_repo::list_active_for_user(state.writer_db(), other.id)
        .await
        .unwrap();
    assert!(matches!(
        local::revoke_other_auth_sessions(&state, id, foreign_jti.as_str()).await,
        Err(AsterError::AuthForbidden(_))
    ));
    assert!(matches!(
        local::revoke_other_auth_sessions(&state, id, "missing-refresh-identity").await,
        Err(AsterError::AuthTokenInvalid(_))
    ));
    // Ownership is also enforced for targeted revocation, before any update is attempted.
    assert!(matches!(
        local::revoke_auth_session(&state, id, &foreign_before[0].id, None).await,
        Err(AsterError::RecordNotFound(_))
    ));
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), other.id)
            .await
            .unwrap(),
        foreign_before
    );

    let current_jti = claims(&state, &current, TokenType::Refresh).jti.unwrap();
    assert!(local::revoke_refresh_token(&state, &current).await.unwrap());
    let revoked = auth_session_repo::find_by_refresh_jti(state.writer_db(), current_jti.as_str())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        local::revoke_other_auth_sessions(&state, id, current_jti.as_str()).await,
        Err(AsterError::AuthTokenInvalid(_))
    ));
    assert_eq!(
        auth_session_repo::find_by_id(state.writer_db(), &revoked.id)
            .await
            .unwrap(),
        Some(revoked)
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), other.id)
            .await
            .unwrap(),
        foreign_before
    );
    assert!(refresh(&state, &foreign).await.is_ok());
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
    assert_eq!(audit_count(&state, id).await, 0);
}

/// Cleanup removes expired rows regardless of revocation, preserves live tombstones and active
/// sessions, and does not advance the account generation. Fixed past/future dates avoid sleeps.
#[actix_web::test]
async fn session_cleanup_only_deletes_expired_rows_and_is_idempotent() {
    let (state, access, token, id) = fixture().await;
    let original = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap()
        .remove(0);
    let now = chrono::Utc::now();
    let mut retained_tombstone = String::new();
    for (expired, revoked) in [(true, false), (true, true), (false, true)] {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut model = original.clone().into_active_model();
        model.id = Set(session_id.clone());
        model.current_refresh_jti = Set(uuid::Uuid::new_v4().to_string());
        model.refresh_expires_at = Set(if expired {
            now - chrono::Duration::days(1)
        } else {
            now + chrono::Duration::days(1)
        });
        model.revoked_at = Set(revoked.then_some(now));
        auth_session_repo::create(state.writer_db(), model)
            .await
            .unwrap();
        if !expired {
            retained_tombstone = session_id;
        }
    }
    assert_eq!(
        local::cleanup_expired_auth_sessions(&state).await.unwrap(),
        2
    );
    assert_eq!(
        local::cleanup_expired_auth_sessions(&state).await.unwrap(),
        0
    );
    assert_eq!(
        auth_session::Entity::find()
            .count(state.writer_db())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        vec![original]
    );
    assert!(
        auth_session_repo::find_by_id(state.writer_db(), &retained_tombstone)
            .await
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some()
    );
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
    assert!(refresh(&state, &token).await.is_ok());
    assert_eq!(
        user_repo::find_by_id(state.writer_db(), id)
            .await
            .unwrap()
            .session_version,
        1
    );
}

/// Corrupt persistence is an infrastructure failure, not confirmed replay: do not rotate,
/// revoke the account or write a reuse audit. Repairing the row leaves the original token usable.
#[actix_web::test]
async fn invalid_persisted_refresh_identifiers_fail_closed_without_reuse_side_effects() {
    use aster_drive::errors::AsterError;

    let (state, access, token, id) = fixture().await;
    let original = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap()
        .remove(0);
    for corrupt_current in [false, true] {
        let mut broken = original.clone().into_active_model();
        if corrupt_current {
            broken.current_refresh_jti = Set(String::new());
        } else {
            broken.previous_refresh_jti = Set(Some("invalid\nidentity".into()));
        }
        let broken = broken.update(state.writer_db()).await.unwrap();
        assert!(matches!(
            refresh(&state, &token).await,
            Err(AsterError::InternalError(_))
        ));
        assert_eq!(
            auth_session_repo::find_by_id(state.writer_db(), &original.id)
                .await
                .unwrap(),
            Some(broken)
        );
        assert_eq!(
            user_repo::find_by_id(state.writer_db(), id)
                .await
                .unwrap()
                .session_version,
            1
        );
        assert_eq!(audit_count(&state, id).await, 0);
        let mut repair = original.clone().into_active_model();
        repair.current_refresh_jti = Set(original.current_refresh_jti.clone());
        repair.previous_refresh_jti = Set(original.previous_refresh_jti.clone());
        repair.update(state.writer_db()).await.unwrap();
    }
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
    assert!(refresh(&state, &token).await.is_ok());
}

/// A zero-row CAS with no committed winner is unresolved infrastructure failure. The conflict
/// port must re-read in a fresh transaction, reject without cookies, and never rotate twice.
#[actix_web::test]
async fn sqlite_unresolved_cas_conflict_returns_no_tokens_and_allows_retry_after_repair() {
    let (state, access, token, id) = fixture().await;
    if state.writer_db().get_database_backend() != sea_orm::DbBackend::Sqlite {
        return;
    }
    let before = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    state.writer_db().execute_unprepared(
        "CREATE TRIGGER ignore_refresh_cas BEFORE UPDATE OF current_refresh_jti ON auth_sessions BEGIN SELECT RAISE(IGNORE); END;"
    ).await.unwrap();
    let app = create_test_app!(state.clone());
    let request = test::TestRequest::post()
        .uri("/api/v1/auth/refresh")
        .insert_header(("Cookie", common::refresh_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .insert_header(("User-Agent", "browser"))
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), 500);
    assert!(common::extract_cookie(&response, "aster_access").is_none());
    assert!(common::extract_cookie(&response, "aster_refresh").is_none());
    let body: serde_json::Value = test::read_body_json(response).await;
    assert_eq!(body["code"], "database.error");
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(audit_count(&state, id).await, 0);
    state
        .writer_db()
        .execute_unprepared("DROP TRIGGER ignore_refresh_cas;")
        .await
        .unwrap();
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
    assert!(refresh(&state, &token).await.is_ok());
}

/// Signed but unknown, nonnumeric or overflowing identities are authentication failures,
/// without persistence effects.
#[actix_web::test]
async fn signed_claims_outside_drive_account_bounds_are_rejected_without_mutation() {
    let (state, access, token, id) = fixture().await;
    let before = auth_session_repo::list_active_for_user(state.writer_db(), id)
        .await
        .unwrap();
    for (subject, version) in [
        ("account-uuid", 1i64),
        ("9223372036854775808", 1),
        ("9999999", 1),
    ] {
        for (credential, kind) in [(&access, TokenType::Access), (&token, TokenType::Refresh)] {
            let mut wire = claims(&state, credential, kind);
            wire.sub = subject.to_string();
            wire.session_version = version;
            let signed = sign_claims(&state, &wire);
            let error = if kind == TokenType::Access {
                local::authenticate_access_token(&state, &signed)
                    .await
                    .unwrap_err()
            } else {
                refresh(&state, &signed).await.unwrap_err()
            };
            assert!(matches!(
                error,
                aster_drive::errors::AsterError::AuthTokenInvalid(_)
            ));
        }
    }
    for kind in [TokenType::Access, TokenType::Refresh] {
        let wire = claims(
            &state,
            match kind {
                TokenType::Access => &access,
                TokenType::Refresh => &token,
            },
            kind,
        );
        let mut raw = serde_json::to_value(&wire).unwrap();
        raw["session_version"] = serde_json::Value::from(u64::MAX);
        let signed = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &raw,
            &jsonwebtoken::EncodingKey::from_secret(state.config.auth.jwt_secret.as_bytes())
                .unwrap(),
        )
        .unwrap();
        let error = if kind == TokenType::Access {
            local::authenticate_access_token(&state, &signed)
                .await
                .unwrap_err()
        } else {
            refresh(&state, &signed).await.unwrap_err()
        };
        assert!(matches!(
            error,
            aster_drive::errors::AsterError::AuthTokenInvalid(_)
        ));
    }
    assert_eq!(
        auth_session_repo::list_active_for_user(state.writer_db(), id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(audit_count(&state, id).await, 0);
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_ok()
    );
    assert!(refresh(&state, &token).await.is_ok());
}

/// Loss of the authority database stays an infrastructure error for access and refresh; neither
/// path may fabricate an authentication rejection, consult old cache or leak replacement tokens.
#[actix_web::test]
async fn writer_unavailability_is_not_mapped_to_authentication_failure() {
    use aster_drive::errors::AsterError;

    let (state, access, token, _) = fixture().await;
    state.writer_db().clone().close().await.unwrap();
    assert!(matches!(
        local::authenticate_access_token(&state, &access).await,
        Err(AsterError::DatabaseConnection(_) | AsterError::DatabaseOperation(_))
    ));
    assert!(matches!(
        refresh(&state, &token).await,
        Err(AsterError::DatabaseConnection(_) | AsterError::DatabaseOperation(_))
    ));
}

/// Rotation's CAS and logout's stable-session update share the same row. Each possible database
/// ordering ends with a tombstone; even a rotation winner's unexpired access pair is then denied.
#[actix_web::test]
async fn concurrent_logout_and_refresh_leave_no_live_credentials_for_the_session() {
    let (state, access, token, _) = fixture().await;
    let (rotation, logout) = tokio::join!(
        refresh(&state, &token),
        local::revoke_refresh_token(&state, &token)
    );
    assert!(logout.unwrap());
    assert!(
        local::authenticate_access_token(&state, &access)
            .await
            .is_err()
    );
    match rotation {
        Ok((late_access, late_refresh)) => {
            assert!(
                local::authenticate_access_token(&state, &late_access)
                    .await
                    .is_err()
            );
            assert!(refresh(&state, &late_refresh).await.is_err());
        }
        Err(error) => assert_eq!(error.code(), "E012"),
    }
}

#[actix_web::test]
async fn logout_writer_failure_does_not_report_success_or_clear_cookies() {
    let (state, _, token, _) = fixture().await;
    match state.writer_db().get_database_backend() {
        sea_orm::DbBackend::Sqlite => {}
        _ => return,
    }
    state.writer_db().execute_unprepared("CREATE TRIGGER fail_logout_revoke BEFORE UPDATE OF revoked_at ON auth_sessions BEGIN SELECT RAISE(ABORT, 'injected revoke failure'); END;").await.unwrap();
    let app = create_test_app!(state.clone());
    let request = test::TestRequest::post()
        .uri("/api/v1/auth/logout")
        .insert_header(("Cookie", common::refresh_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let response = test::call_service(&app, request).await;
    assert_eq!(response.status(), 500);
    assert!(common::extract_cookie(&response, "aster_refresh").is_none());
}
