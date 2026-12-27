//! WebDAV 子模块：`auth`。

#[path = "auth/cache.rs"]
mod cache;
#[path = "auth/rate_limit.rs"]
mod rate_limit;

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::db::repository::webdav_account_repo;
use crate::errors::{AsterError, MapAsterErr};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::shared::DUMMY_PASSWORD_HASH;
use crate::services::workspace::storage::WorkspaceStorageScope;

/// WebDAV 认证结果
#[derive(Debug)]
pub(crate) struct WebdavAuthResult {
    pub(crate) account_id: i64,
    pub(crate) access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    pub(crate) scope: WorkspaceStorageScope,
    /// 限制访问范围：None = 全部，Some(folder_id) = 只能访问该文件夹及子目录
    pub(crate) root_folder_id: Option<i64>,
}

#[derive(Debug)]
pub(crate) enum WebdavAuthError {
    Rejected,
    RateLimited { retry_after: u64 },
}

impl From<AsterError> for WebdavAuthError {
    fn from(_error: AsterError) -> Self {
        Self::Rejected
    }
}

pub(crate) use rate_limit::WebdavAuthProtection;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedWebdavAuth {
    account_id: i64,
    verifier_fingerprint: String,
}

/// 缓存只证明某个密码对应的 verifier 曾验证成功，不代表当前仍有资源访问权。
/// 每次使用都从 writer 验证 credential/owner/team；失效通知只是加速清理。
async fn authorize_account(
    state: &impl SharedRuntimeState,
    account: &aster_drive_model::entities::webdav_account::Model,
) -> Result<WebdavAuthResult, WebdavAuthError> {
    match account.is_active {
        true => {}
        false => {
            return Err(AsterError::auth_invalid_credentials("invalid WebDAV credentials").into());
        }
    }
    let scope = match account.team_id {
        Some(team_id) => WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: account.user_id,
        },
        None => WorkspaceStorageScope::Personal {
            user_id: account.user_id,
        },
    };
    let access_constraints =
        crate::services::workspace::scope::WorkspaceAccessConstraints::for_webdav(
            account.id,
            aster_forge_crypto::sha256_hex(account.password_hash.as_bytes()),
            account.root_folder_id,
            !account.access_mode.allows_mutation(),
        );
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &access_constraints,
    )
    .await?;
    Ok(WebdavAuthResult {
        account_id: account.id,
        scope,
        root_folder_id: account.root_folder_id,
        access_constraints,
    })
}

pub(crate) async fn invalidate_webdav_auth_for_username(
    state: &impl SharedRuntimeState,
    username: &str,
) {
    cache::invalidate_for_username(state, username).await;
}

pub(crate) async fn invalidate_webdav_auth_for_user(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<(), AsterError> {
    let accounts = webdav_account_repo::find_all_by_user(state.writer_db(), user_id).await?;
    for account in accounts {
        invalidate_webdav_auth_for_username(state, &account.username).await;
    }
    Ok(())
}

pub(crate) async fn invalidate_webdav_auth_for_team(
    state: &impl SharedRuntimeState,
    team_id: i64,
) -> Result<(), AsterError> {
    let accounts = webdav_account_repo::find_by_team(state.writer_db(), team_id).await?;
    for account in accounts {
        invalidate_webdav_auth_for_username(state, &account.username).await;
    }
    Ok(())
}

pub(crate) async fn invalidate_webdav_auth_for_team_member(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
) -> Result<(), AsterError> {
    let accounts =
        webdav_account_repo::find_by_team_and_user(state.writer_db(), team_id, user_id).await?;
    for account in accounts {
        invalidate_webdav_auth_for_username(state, &account.username).await;
    }
    Ok(())
}

/// 从 WebDAV 请求头提取并认证用户
///
/// 支持：
/// 1. `Authorization: Basic base64(username:password)` — 查 webdav_accounts 表
pub(crate) async fn authenticate_webdav(
    request: &actix_web::HttpRequest,
    state: &impl SharedRuntimeState,
) -> Result<WebdavAuthResult, WebdavAuthError> {
    let auth_header = request
        .headers()
        .get(actix_web::http::header::AUTHORIZATION)
        .and_then(|v: &actix_web::http::header::HeaderValue| v.to_str().ok())
        .ok_or_else(|| AsterError::auth_token_invalid("missing Authorization header"))?;

    if let Some(basic) = auth_header.strip_prefix("Basic ") {
        authenticate_basic(basic.trim(), request, state).await
    } else {
        Err(AsterError::auth_token_invalid("unsupported auth scheme").into())
    }
}

/// Basic Auth: 查 webdav_accounts 表（独立于登录密码）
async fn authenticate_basic(
    encoded: &str,
    request: &actix_web::HttpRequest,
    state: &impl SharedRuntimeState,
) -> Result<WebdavAuthResult, WebdavAuthError> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_aster_err_with(|| AsterError::auth_invalid_credentials("invalid base64"))?;

    let credentials = String::from_utf8(decoded)
        .map_aster_err_with(|| AsterError::auth_invalid_credentials("invalid utf8"))?;

    let (username, password) = credentials
        .split_once(':')
        .ok_or_else(|| AsterError::auth_invalid_credentials("invalid basic auth format"))?;

    if let Some(cached) = cache::load_auth(state, username, password)
        .await
        .map_err(AsterError::from)?
    {
        // 不接受缓存里的旧 user/team/root。密码轮换也改变 verifier，旧密码缓存
        // 即使在撤销后被并发请求重新填入，也无法通过当前数据库事实复核。
        let account =
            webdav_account_repo::find_for_authorization(state.writer_db(), cached.account_id)
                .await?
                .ok_or_else(|| {
                    AsterError::auth_invalid_credentials("invalid WebDAV credentials")
                })?;
        match account.username == username
            && aster_forge_crypto::sha256_hex(account.password_hash.as_bytes())
                == cached.verifier_fingerprint
        {
            true => {}
            false => {
                return Err(
                    AsterError::auth_invalid_credentials("invalid WebDAV credentials").into(),
                );
            }
        }
        return authorize_account(state, &account).await;
    }

    let protection = request
        .app_data::<actix_web::web::Data<WebdavAuthProtection>>()
        .ok_or_else(|| AsterError::internal_error("WebDAV auth protection is not configured"))?;
    protection
        .check_ip(request, state.cache().clone())
        .await
        .map_err(|retry_after| WebdavAuthError::RateLimited { retry_after })?;
    rate_limit::check_username_backoff(state, protection.enabled(), username)
        .await
        .map_err(|retry_after| WebdavAuthError::RateLimited { retry_after })?;

    // 查 WebDAV 专用账号。未知用户名先用 dummy hash 做同样的 Argon2 校验，再判断账号状态：
    // 未知、禁用与密码错误的响应和退避计数一致，都做一次 Argon2 校验（耗时随存储哈希的参数，
    // dummy 使用默认工作因子），不在校验前按账号状态提前返回。
    let account = webdav_account_repo::find_by_username(state.writer_db(), username).await?;
    let password_verification = state
        .runtime_config()
        .password_hash_runtime()
        .verify_password(
            password,
            account.as_ref().map_or(DUMMY_PASSWORD_HASH, |account| {
                account.password_hash.as_str()
            }),
        )
        .await
        .map_err(AsterError::from)?;
    let account = match account {
        Some(account) if account.is_active && password_verification.is_valid() => account,
        account => {
            if let Some(account) = account.filter(|account| !account.is_active) {
                tracing::info!(
                    webdav_account_id = account.id,
                    "webdav login rejected: webdav account is disabled"
                );
            }
            rate_limit::record_username_failure(state, protection.enabled(), username).await;
            return Err(AsterError::auth_invalid_credentials("invalid WebDAV credentials").into());
        }
    };

    let verified_hash = account.password_hash.clone();
    if password_verification.needs_rehash() {
        crate::services::webdav::account::upgrade_password_hash_if_needed(state, &account, password)
            .await
    }

    // Rehash 或并发改密都可能更新 verifier。只绑定重新加载后的值而不验证，会把
    // 旧密码验证的成功结果错误升级成新密码的凭据。仅 verifier 改变时再验证一次。
    let account = webdav_account_repo::find_by_id(state.writer_db(), account.id).await?;
    match account.password_hash == verified_hash {
        true => {}
        false => match state
            .runtime_config()
            .password_hash_runtime()
            .verify_password(password, &account.password_hash)
            .await
            .map_err(AsterError::from)?
            .is_valid()
        {
            true => {}
            false => {
                return Err(
                    AsterError::auth_invalid_credentials("invalid WebDAV credentials").into(),
                );
            }
        },
    }
    let result = authorize_account(state, &account).await?;
    cache::store_auth(
        state,
        username,
        password,
        &CachedWebdavAuth {
            account_id: account.id,
            verifier_fingerprint: aster_forge_crypto::sha256_hex(account.password_hash.as_bytes()),
        },
    )
    .await
    .map_err(AsterError::from)?;
    rate_limit::clear_username_failures(state, protection.enabled(), username).await;
    tracing::debug!(username_hash = %cache::username_cache_component(username), "webdav auth cache miss");
    Ok(result)
}

#[cfg(test)]
mod update_tests;

#[cfg(test)]
mod tests {
    use super::{
        WebdavAuthError, WebdavAuthProtection, authenticate_webdav,
        invalidate_webdav_auth_for_username,
    };
    use crate::config::{Config, DatabaseConfig, RateLimitTier, RuntimeConfig};
    use crate::runtime::PrimaryAppState;
    use crate::services::mail::sender;
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use actix_web::http::header::{self, HeaderValue};
    use actix_web::{HttpRequest, test, web};
    use aster_drive_migration::Migrator;
    use aster_drive_model::entities::{user, webdav_account};
    use aster_drive_model::types::{UserRole, UserStatus};
    use aster_forge_cache as cache;
    use aster_forge_cache::CacheConfig;
    use aster_forge_crypto::{
        PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
    };
    use aster_forge_utils::net::TrustedProxies;
    use base64::Engine;
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    use std::num::{NonZeroU32, NonZeroU64};
    use std::sync::Arc;

    fn password_hash_policy(memory_kib: u32) -> PasswordHashPolicy {
        PasswordHashPolicy::new(
            PasswordHashWorkFactor::new(memory_kib, 1, 1, 32).unwrap(),
            PasswordHashVerificationLimits::new(64 * 1024, 3, 4, 32).unwrap(),
        )
        .unwrap()
    }

    pub(super) async fn build_auth_test_state() -> PrimaryAppState {
        let db = crate::db::connect_with_metrics(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("webdav auth test database should connect");
        Migrator::up(&db, None)
            .await
            .expect("webdav auth test migrations should succeed");

        let runtime_config = Arc::new(
            RuntimeConfig::with_password_hash_policy(1, password_hash_policy(16))
                .expect("webdav auth test password hash policy should be valid"),
        );
        let cache = cache::create_cache(
            &CacheConfig::default(),
            cache::CacheBackendFailurePolicy::ReturnError,
            cache::CacheMetrics::disabled(),
        )
        .await
        .expect("webdav auth test memory cache should build");
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        let forge_stores = crate::runtime::test_support::TestForgeStores::connect(&db).await;
        let outbox_dispatcher = forge_stores.mail_outbox(
            runtime_config.clone(),
            sender::runtime_sender(runtime_config.clone()),
        );
        PrimaryAppState {
            audit_writer: forge_stores.audit_writer.clone(),
            clock: forge_stores.clock.clone(),
            audit_store: forge_stores.audit_store.clone(),
            account_store: forge_stores.account_store.clone(),
            audit_health_checkpoint: forge_stores.audit_health_checkpoint.clone(),
            system_config: forge_stores.system_config.clone(),
            runtime_lease_store: forge_stores.runtime_lease_store.clone(),
            scheduled_task_store: forge_stores.scheduled_task_store.clone(),
            mail_outbox_store: forge_stores.mail_outbox_store.clone(),
            db_handles: aster_forge_db::DbHandles::single(db),
            driver_registry: Arc::new(
                DriverRegistry::noop().expect("built-in storage connector registry"),
            ),
            runtime_config: runtime_config.clone(),
            policy_snapshot: Arc::new(PolicySnapshot::new()),
            config: Arc::new(Config::default()),
            cache,
            config_sync: aster_forge_config::system::ConfigSyncRuntime::disabled(
                aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive"),
                aster_forge_utils::id::RuntimeId::generate(),
            ),
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: sender::runtime_sender(runtime_config),
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(),
            mail_outbox: outbox_dispatcher,
            task_queue: forge_stores.task_queue.clone(),
        }
    }

    pub(super) async fn seed_webdav_account(
        state: &PrimaryAppState,
    ) -> (String, String, i64, i64, Option<i64>) {
        let now = Utc::now();
        let user = user::ActiveModel {
            username: Set("webdav-auth-user".to_string()),
            email: Set("webdav-auth-user@example.com".to_string()),
            password_hash: Set("unused".to_string()),
            role: Set(UserRole::User),
            status: Set(UserStatus::Active),
            session_version: Set(0),
            email_verified_at: Set(Some(now)),
            pending_email: Set(None),
            storage_used: Set(0),
            storage_quota: Set(0),
            policy_group_id: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(None),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("webdav auth test user should be inserted");

        let username = "webdav-auth".to_string();
        let password = "webdav-pass".to_string();
        let root_folder_id = Some(123);

        let account = webdav_account::ActiveModel {
            user_id: Set(user.id),
            username: Set(username.clone()),
            password_hash: Set(state
                .runtime_config()
                .password_hash_runtime()
                .hash_password(&password)
                .await
                .expect("webdav auth test password hash should work")
                .into_string()),
            root_folder_id: Set(root_folder_id),
            is_active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("webdav auth test account should be inserted");

        (username, password, user.id, account.id, root_folder_id)
    }

    fn request_with_auth(
        value: HeaderValue,
        protection: WebdavAuthProtection,
        peer: &str,
        forwarded_for: Option<&str>,
    ) -> HttpRequest {
        let mut request = test::TestRequest::default();
        request = request
            .peer_addr(peer.parse().expect("test peer address should parse"))
            .insert_header((header::AUTHORIZATION, value))
            .app_data(web::Data::new(protection));
        if let Some(forwarded_for) = forwarded_for {
            request = request.insert_header(("X-Forwarded-For", forwarded_for));
        }
        request.to_http_request()
    }

    fn default_protection() -> WebdavAuthProtection {
        WebdavAuthProtection::new(
            &RateLimitTier {
                enabled: true,
                ..RateLimitTier::default()
            },
            TrustedProxies::default(),
        )
    }

    fn strict_protection(trusted_proxies: &[String]) -> WebdavAuthProtection {
        WebdavAuthProtection::new(
            &RateLimitTier {
                enabled: true,
                seconds_per_request: NonZeroU64::new(60).unwrap(),
                burst_size: NonZeroU32::new(1).unwrap(),
            },
            TrustedProxies::parse(trusted_proxies).expect("trusted proxies should parse"),
        )
    }

    fn wide_protection() -> WebdavAuthProtection {
        WebdavAuthProtection::new(
            &RateLimitTier {
                enabled: true,
                seconds_per_request: NonZeroU64::new(1).unwrap(),
                burst_size: NonZeroU32::new(100).unwrap(),
            },
            TrustedProxies::default(),
        )
    }

    pub(super) fn basic_request(username: &str, password: &str) -> HttpRequest {
        basic_request_with(username, password, default_protection(), "127.0.0.1:12345")
    }

    fn basic_request_with(
        username: &str,
        password: &str,
        protection: WebdavAuthProtection,
        peer: &str,
    ) -> HttpRequest {
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        request_with_auth(
            HeaderValue::from_str(&format!("Basic {encoded}"))
                .expect("basic auth header should be valid"),
            protection,
            peer,
            None,
        )
    }

    fn bearer_request(token: &str) -> HttpRequest {
        request_with_auth(
            HeaderValue::from_str(&format!("Bearer {token}"))
                .expect("bearer auth header should be valid"),
            default_protection(),
            "127.0.0.1:12345",
            None,
        )
    }

    #[actix_web::test]
    async fn basic_auth_succeeds() {
        let state = build_auth_test_state().await;
        let (username, password, user_id, account_id, root_folder_id) =
            seed_webdav_account(&state).await;

        let result = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("basic auth should succeed");

        assert_eq!(result.account_id, account_id);
        assert_eq!(result.scope.actor_user_id(), user_id);
        assert_eq!(result.root_folder_id, root_folder_id);
    }

    /// 确定性模拟“撤销先提交，旧认证后回填”，而非依赖 sleep 撞竞争窗口。
    #[actix_web::test]
    async fn cached_basic_auth_rejects_revocation_after_stale_cache_republication() {
        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .unwrap();
        let stale = super::cache::load_auth(&state, &username, &password)
            .await
            .unwrap()
            .unwrap();
        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.is_active = Set(false);
        active.update(state.writer_db()).await.unwrap();
        // 故意绕过失效通知并回填撤销前的值：当前数据库资格仍必须拒绝它。
        super::cache::store_auth(&state, &username, &password, &stale)
            .await
            .unwrap();
        assert!(matches!(
            authenticate_webdav(&basic_request(&username, &password), &state).await,
            Err(WebdavAuthError::Rejected)
        ));
    }

    #[actix_web::test]
    async fn cached_basic_auth_rechecks_password_verifier_without_invalidation() {
        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .unwrap();
        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.password_hash = Set(state
            .runtime_config()
            .password_hash_runtime()
            .hash_password("new-webdav-password")
            .await
            .unwrap()
            .into_string());
        active.update(state.writer_db()).await.unwrap();
        assert!(matches!(
            authenticate_webdav(&basic_request(&username, &password), &state).await,
            Err(WebdavAuthError::Rejected)
        ));
        authenticate_webdav(&basic_request(&username, "new-webdav-password"), &state)
            .await
            .expect("current password remains usable after rotation");
    }

    #[actix_web::test]
    async fn cached_basic_auth_rechecks_disabled_actor_without_invalidation() {
        let state = build_auth_test_state().await;
        let (username, password, user_id, _, _) = seed_webdav_account(&state).await;
        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .unwrap();
        let actor = crate::db::repository::user_repo::find_by_id(state.writer_db(), user_id)
            .await
            .unwrap();
        let mut active = actor.into_active_model();
        active.status = Set(UserStatus::Disabled);
        active.update(state.writer_db()).await.unwrap();
        assert!(matches!(
            authenticate_webdav(&basic_request(&username, &password), &state).await,
            Err(WebdavAuthError::Rejected)
        ));
    }

    #[actix_web::test]
    async fn basic_auth_upgrades_legacy_password_hash_before_caching() {
        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        let legacy_hash = hash_password(&password, &password_hash_policy(8)).unwrap();
        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.password_hash = Set(legacy_hash);
        active.update(state.writer_db()).await.unwrap();

        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("legacy WebDAV password should authenticate");

        let upgraded =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        assert!(
            upgraded
                .password_hash
                .starts_with("$argon2id$v=19$m=16,t=1,p=1$")
        );

        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("cached WebDAV authentication should remain valid after rehash");
    }

    #[actix_web::test]
    async fn basic_auth_wrong_password_returns_invalid_credentials() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;

        let err = authenticate_webdav(&basic_request(&username, "wrong-password"), &state)
            .await
            .expect_err("wrong password should fail");

        assert!(matches!(err, WebdavAuthError::Rejected));
    }

    #[actix_web::test]
    async fn bearer_auth_returns_unsupported_auth_scheme() {
        let state = build_auth_test_state().await;

        let err = authenticate_webdav(&bearer_request("jwt-token"), &state)
            .await
            .expect_err("bearer auth should be rejected");

        assert!(matches!(err, WebdavAuthError::Rejected));
    }

    #[actix_web::test]
    async fn cached_basic_auth_rejects_disabled_account_after_invalidation() {
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;

        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("first auth should populate cache");

        let account = crate::db::repository::webdav_account_repo::find_by_username(
            state.writer_db(),
            &username,
        )
        .await
        .expect("account lookup should work")
        .expect("account should exist");
        let mut active = account.into_active_model();
        active.is_active = Set(false);
        active
            .update(state.writer_db())
            .await
            .expect("account disable should work");
        invalidate_webdav_auth_for_username(&state, &username).await;

        let err = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect_err("invalidated auth should reject a disabled account immediately");

        assert!(matches!(err, WebdavAuthError::Rejected));
    }

    #[actix_web::test]
    async fn cached_basic_auth_rejects_changed_password_after_invalidation() {
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;

        authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("first auth should populate cache");

        let account = crate::db::repository::webdav_account_repo::find_by_username(
            state.writer_db(),
            &username,
        )
        .await
        .expect("account lookup should work")
        .expect("account should exist");
        let mut active = account.into_active_model();
        active.password_hash = Set(state
            .runtime_config()
            .password_hash_runtime()
            .hash_password("new-webdav-password")
            .await
            .expect("webdav auth test password hash should work")
            .into_string());
        active
            .update(state.writer_db())
            .await
            .expect("password update should work");
        invalidate_webdav_auth_for_username(&state, &username).await;

        let err = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect_err("invalidated auth should reject the old password immediately");

        assert!(matches!(err, WebdavAuthError::Rejected));
    }

    #[actix_web::test]
    async fn missing_authorization_header_returns_token_invalid() {
        let state = build_auth_test_state().await;

        let request = test::TestRequest::default().to_http_request();
        let err = authenticate_webdav(&request, &state)
            .await
            .expect_err("missing Authorization header should fail");

        assert!(matches!(err, WebdavAuthError::Rejected));
    }

    #[actix_web::test]
    async fn cached_success_bypasses_ip_limiter() {
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;
        let protection = strict_protection(&[]);

        authenticate_webdav(
            &basic_request_with(&username, &password, protection.clone(), "127.0.0.1:12345"),
            &state,
        )
        .await
        .expect("first auth should populate cache");

        authenticate_webdav(
            &basic_request_with(&username, &password, protection, "127.0.0.1:12345"),
            &state,
        )
        .await
        .expect("cached auth should not consume the IP limiter");
    }

    #[actix_web::test]
    async fn ip_limiter_uses_forwarded_ip_only_for_trusted_proxy() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = strict_protection(&["10.0.0.0/8".to_string()]);

        let first = request_with_auth(
            HeaderValue::from_str(&format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:wrong-one"))
            ))
            .unwrap(),
            protection.clone(),
            "10.0.0.5:12345",
            Some("203.0.113.9"),
        );
        assert!(matches!(
            authenticate_webdav(&first, &state).await,
            Err(WebdavAuthError::Rejected)
        ));

        let second = request_with_auth(
            HeaderValue::from_str(&format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:wrong-two"))
            ))
            .unwrap(),
            protection,
            "10.0.0.6:12345",
            Some("203.0.113.9"),
        );
        assert!(matches!(
            authenticate_webdav(&second, &state).await,
            Err(WebdavAuthError::RateLimited { .. })
        ));
    }

    #[actix_web::test]
    async fn malformed_basic_auth_variants_are_rejected() {
        let state = build_auth_test_state().await;
        let variants = [
            HeaderValue::from_static("Basic !!!"),
            HeaderValue::from_static("Basic /w=="),
            HeaderValue::from_str(&format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("missing-separator")
            ))
            .unwrap(),
        ];

        for value in variants {
            let request = request_with_auth(value, wide_protection(), "127.0.0.1:12345", None);
            assert!(matches!(
                authenticate_webdav(&request, &state).await,
                Err(WebdavAuthError::Rejected)
            ));
        }
    }

    #[actix_web::test]
    async fn missing_peer_falls_back_to_localhost_for_ip_limit() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = strict_protection(&[]);

        for (password, expected_rate_limit) in [("wrong-one", false), ("wrong-two", true)] {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            let request = test::TestRequest::default()
                .insert_header((header::AUTHORIZATION, format!("Basic {encoded}")))
                .app_data(web::Data::new(protection.clone()))
                .to_http_request();
            assert_eq!(
                matches!(
                    authenticate_webdav(&request, &state).await,
                    Err(WebdavAuthError::RateLimited { .. })
                ),
                expected_rate_limit
            );
        }
    }

    #[actix_web::test]
    async fn untrusted_peer_cannot_merge_ip_buckets_with_forwarded_header() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = strict_protection(&["10.0.0.0/8".to_string()]);

        for (password, peer) in [
            ("wrong-one", "198.51.100.10:12345"),
            ("wrong-two", "198.51.100.11:12345"),
        ] {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
            let request = request_with_auth(
                HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
                protection.clone(),
                peer,
                Some("203.0.113.9"),
            );
            assert!(matches!(
                authenticate_webdav(&request, &state).await,
                Err(WebdavAuthError::Rejected)
            ));
        }
    }

    #[actix_web::test]
    async fn username_backoff_applies_across_rotating_ips_before_password_verify() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = wide_protection();

        for (index, password) in ["wrong-one", "wrong-two", "wrong-three"]
            .into_iter()
            .enumerate()
        {
            let peer = format!("198.51.100.{}:12345", index + 10);
            assert!(matches!(
                authenticate_webdav(
                    &basic_request_with(&username, password, protection.clone(), &peer),
                    &state,
                )
                .await,
                Err(WebdavAuthError::Rejected)
            ));
        }

        let account = crate::db::repository::webdav_account_repo::find_by_username(
            state.writer_db(),
            &username,
        )
        .await
        .unwrap()
        .unwrap();
        let mut active = account.into_active_model();
        active.password_hash = Set("broken-password-hash".to_string());
        active.update(state.writer_db()).await.unwrap();

        assert!(matches!(
            authenticate_webdav(
                &basic_request_with(
                    &username,
                    "would-trigger-hash-error",
                    protection,
                    "198.51.100.99:12345",
                ),
                &state,
            )
            .await,
            Err(WebdavAuthError::RateLimited { .. })
        ));
    }

    /// Four Basic Auth attempts from rotating addresses: whether each was rate limited.
    async fn backoff_transcript(
        state: &PrimaryAppState,
        username: &str,
        password: &str,
    ) -> Vec<bool> {
        let mut outcomes = Vec::new();
        for index in 0..4 {
            let peer = format!("198.51.100.{}:12345", index + 30);
            let outcome = authenticate_webdav(
                &basic_request_with(username, password, wide_protection(), &peer),
                state,
            )
            .await;
            assert!(outcome.is_err(), "{username} must not authenticate");
            outcomes.push(matches!(outcome, Err(WebdavAuthError::RateLimited { .. })));
        }
        outcomes
    }

    async fn disable_account(
        state: &PrimaryAppState,
        account_id: i64,
        password_hash: Option<&str>,
    ) {
        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.is_active = Set(false);
        if let Some(password_hash) = password_hash {
            active.password_hash = Set(password_hash.to_string());
        }
        active.update(state.writer_db()).await.unwrap();
    }

    /// Unknown usernames, wrong passwords and disabled accounts (even with the right password)
    /// are rejected alike and count toward the same per-username backoff.
    #[actix_web::test]
    async fn every_rejection_counts_toward_the_username_backoff_alike() {
        let expected = [false, false, false, true];
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;
        assert_eq!(
            backoff_transcript(&state, "webdav-unknown", &password).await,
            expected
        );
        assert_eq!(
            backoff_transcript(&state, &username, "wrong-password").await,
            expected
        );

        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        disable_account(&state, account_id, None).await;
        assert_eq!(
            backoff_transcript(&state, &username, &password).await,
            expected
        );
    }

    /// A disabled account's password is verified before its state: with a verifier that cannot
    /// be checked every attempt fails inside verification, and those internal errors are not
    /// counted, where a state-first check would have counted three rejections and backed off.
    #[actix_web::test]
    async fn disabled_account_verifies_the_password_before_its_state() {
        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        disable_account(&state, account_id, Some("broken-password-hash")).await;
        assert_eq!(
            backoff_transcript(&state, &username, &password).await,
            [false, false, false, false]
        );
    }

    #[actix_web::test]
    async fn successful_authentication_clears_username_failure_state() {
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;
        let protection = wide_protection();

        for wrong_password in ["wrong-one", "wrong-two"] {
            assert!(matches!(
                authenticate_webdav(
                    &basic_request_with(
                        &username,
                        wrong_password,
                        protection.clone(),
                        "198.51.100.20:12345",
                    ),
                    &state,
                )
                .await,
                Err(WebdavAuthError::Rejected)
            ));
        }
        authenticate_webdav(
            &basic_request_with(
                &username,
                &password,
                protection.clone(),
                "198.51.100.21:12345",
            ),
            &state,
        )
        .await
        .expect("correct password should clear failure state");
        invalidate_webdav_auth_for_username(&state, &username).await;

        assert!(matches!(
            authenticate_webdav(
                &basic_request_with(
                    &username,
                    "wrong-after-success",
                    protection,
                    "198.51.100.22:12345",
                ),
                &state,
            )
            .await,
            Err(WebdavAuthError::Rejected)
        ));
    }

    #[actix_web::test]
    async fn disabled_rate_limit_does_not_accumulate_ip_or_username_state() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = WebdavAuthProtection::new(
            &RateLimitTier {
                enabled: false,
                seconds_per_request: NonZeroU64::new(60).unwrap(),
                burst_size: NonZeroU32::new(1).unwrap(),
            },
            TrustedProxies::default(),
        );

        for index in 0..10 {
            assert!(matches!(
                authenticate_webdav(
                    &basic_request_with(
                        &username,
                        &format!("wrong-{index}"),
                        protection.clone(),
                        "127.0.0.1:12345",
                    ),
                    &state,
                )
                .await,
                Err(WebdavAuthError::Rejected)
            ));
        }
    }

    /// A read-only account authenticates normally; the denial lives in the
    /// authorization constraints, applies on the cached path, and follows a
    /// later flip back to read_write without any invalidation notice.
    #[actix_web::test]
    async fn read_only_account_authenticates_and_carries_mutation_ceiling() {
        use crate::api::api_error_code::ApiErrorCode;
        use crate::services::workspace::scope::{
            WorkspaceOperation, WorkspaceStorageScope, authorize_workspace_mutation,
            authorize_workspace_on,
        };
        use aster_drive_model::types::WebdavAccessMode;

        let state = build_auth_test_state().await;
        let (username, password, _, account_id, _) = seed_webdav_account(&state).await;
        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.access_mode = Set(WebdavAccessMode::ReadOnly);
        active.update(state.writer_db()).await.unwrap();

        let result = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("a read-only account must still authenticate");
        let scope = WorkspaceStorageScope::Personal {
            user_id: result.scope.actor_user_id(),
        };
        authorize_workspace_on(
            state.writer_db(),
            scope,
            WorkspaceOperation::ReadMetadata,
            &result.access_constraints,
        )
        .await
        .expect("read-only accounts keep read access");
        let error = authorize_workspace_mutation(
            state.writer_db(),
            scope,
            WorkspaceOperation::UpdateContent,
            &result.access_constraints,
        )
        .await;
        let error = match error {
            Err(error) => error,
            Ok(_) => panic!("read-only accounts must deny mutations"),
        };
        assert_eq!(error.api_error_code(), ApiErrorCode::WebdavAccessReadOnly);

        let cached = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("second authentication exercises the auth cache");
        assert!(
            authorize_workspace_mutation(
                state.writer_db(),
                WorkspaceStorageScope::Personal {
                    user_id: cached.scope.actor_user_id(),
                },
                WorkspaceOperation::UpdateMetadata,
                &cached.access_constraints,
            )
            .await
            .is_err()
        );

        let account =
            crate::db::repository::webdav_account_repo::find_by_id(state.writer_db(), account_id)
                .await
                .unwrap();
        let mut active = account.into_active_model();
        active.access_mode = Set(WebdavAccessMode::ReadWrite);
        active.update(state.writer_db()).await.unwrap();
        let flipped = authenticate_webdav(&basic_request(&username, &password), &state)
            .await
            .expect("authentication after flipping back to read_write");
        authorize_workspace_mutation(
            state.writer_db(),
            WorkspaceStorageScope::Personal {
                user_id: flipped.scope.actor_user_id(),
            },
            WorkspaceOperation::UpdateMetadata,
            &flipped.access_constraints,
        )
        .await
        .expect("a flip back to read_write must take effect on the next request");
    }
}
