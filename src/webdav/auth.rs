//! WebDAV 子模块：`auth`。

#[path = "auth/cache.rs"]
mod cache;
#[path = "auth/rate_limit.rs"]
mod rate_limit;

use base64::Engine;
use serde::{Deserialize, Serialize};

use aster_forge_auth::AccountId;
use aster_forge_auth::accounts::AccountStatus;
use aster_forge_auth::credentials::{
    Admission, CredentialAccount, CredentialAttempt, CredentialIdentifier, CredentialOutcome,
    ExactIdentifier, IdentifierParser, LoginStore, PasswordHash,
};
use aster_forge_utils::reverse_dns::ReverseDns;

use crate::db::repository::webdav_account_repo;
use crate::errors::{AsterError, MapAsterErr};
use crate::runtime::SharedRuntimeState;
use crate::services::workspace::storage::WorkspaceStorageScope;

/// The exact-identifier namespace of WebDAV account names.
const WEBDAV_ACCOUNTS_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.drive.webdav");

/// WebDAV Basic auth user-ids: 1–64 bytes of visible ASCII (`0x21..=0x7e`, no space) without
/// `:`, matched exactly as RFC 7617 requires.
#[derive(Debug, Clone, Copy)]
pub struct WebdavAccounts;

impl IdentifierParser for WebdavAccounts {
    type Identifier = ExactIdentifier;

    fn parse_identifier(&self, submitted: &str) -> Option<ExactIdentifier> {
        let visible = submitted
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':');
        if !(1..=64).contains(&submitted.len()) || !visible {
            return None;
        }
        ExactIdentifier::new(WEBDAV_ACCOUNTS_NAMESPACE, submitted).ok()
    }
}

/// A WebDAV account row as credential admission sees it.
pub struct WebdavLoginAccount {
    model: aster_drive_model::entities::webdav_account::Model,
}

impl CredentialAccount for WebdavLoginAccount {
    fn login_key(&self) -> &str {
        &self.model.username
    }

    fn password_hash(&self) -> Option<&str> {
        Some(&self.model.password_hash)
    }
}

/// Why a verified WebDAV password is refused admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebdavRefusal {
    /// The WebDAV account is disabled.
    Disabled,
    /// The owning account is gone or disabled.
    OwnerDisabled,
    /// The workspace grant no longer allows metadata access for this credential.
    Workspace,
}

/// Admission checks and fenced hash replacement for Drive's WebDAV accounts.
pub struct WebdavLogins<'a, S: SharedRuntimeState> {
    state: &'a S,
}

impl<S: SharedRuntimeState + Sync> LoginStore<WebdavLoginAccount> for WebdavLogins<'_, S> {
    type Refusal = WebdavRefusal;
    type Error = AsterError;

    async fn refusal(
        &self,
        account: &WebdavLoginAccount,
    ) -> Result<Option<WebdavRefusal>, AsterError> {
        if !account.model.is_active {
            return Ok(Some(WebdavRefusal::Disabled));
        }
        let owner = self
            .state
            .account_kernel()
            .accounts()
            .find_in(
                self.state.writer_db(),
                AccountId::new(account.model.user_id),
            )
            .await
            .map_err(AsterError::from)?;
        if !owner.is_some_and(|owner| owner.status() == AccountStatus::Active) {
            return Ok(Some(WebdavRefusal::OwnerDisabled));
        }
        if authorize_account(self.state, &account.model).await.is_err() {
            return Ok(Some(WebdavRefusal::Workspace));
        }
        Ok(None)
    }

    async fn replace_hash(
        &self,
        account: &WebdavLoginAccount,
        new: &PasswordHash,
    ) -> Result<(), AsterError> {
        let updated = webdav_account_repo::update_password_hash_if_current(
            self.state.writer_db(),
            account.model.id,
            &account.model.password_hash,
            new.as_str(),
        )
        .await?;
        if updated {
            tracing::info!(
                webdav_account_id = account.model.id,
                "upgraded WebDAV password hash policy"
            );
        } else {
            tracing::debug!(
                webdav_account_id = account.model.id,
                "skipped WebDAV password hash upgrade after concurrent credential change"
            );
        }
        Ok(())
    }
}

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
    let owner = state
        .account_kernel()
        .accounts()
        .find_in(state.writer_db(), AccountId::new(account.user_id))
        .await
        .map_err(AsterError::from)?;
    if !owner.is_some_and(|owner| owner.status() == AccountStatus::Active) {
        return Err(AsterError::auth_invalid_credentials("invalid WebDAV credentials").into());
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

/// Invalidates one username's cached WebDAV verifications through the process cache, for
/// callers inside an account transaction that only hold the cache handle.
pub(crate) async fn invalidate_webdav_auth_for_username_cache(
    process_cache: &std::sync::Arc<dyn aster_forge_cache::CacheBackend>,
    username: &str,
) {
    process_cache
        .invalidate_group(&cache::auth_cache_username_group(username))
        .await;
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

/// Checks `password` for an existing WebDAV account through Forge's verifier and Drive's
/// admission (fenced hash replacement included), for service-level credential tests.
pub(crate) async fn admit_password_for_account<S: SharedRuntimeState + Sync>(
    state: &S,
    account: &aster_drive_model::entities::webdav_account::Model,
    password: &str,
) -> Result<bool, AsterError> {
    let client = crate::services::auth::local::RequestClient::synthetic(Some("127.0.0.1"), None);
    let verifier = state.account_kernel().webdav_credentials();
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: &account.username,
                password,
                source: client.address,
            },
            |identifier: &ExactIdentifier| {
                let key = identifier.login_key().to_owned();
                let account = account.clone();
                async move {
                    Ok::<Option<WebdavLoginAccount>, AsterError>(
                        (account.username == key).then_some(WebdavLoginAccount { model: account }),
                    )
                }
            },
        )
        .await
        .map_err(|error| match error {
            aster_forge_auth::credentials::CredentialError::Lookup(error) => error,
            aster_forge_auth::credentials::CredentialError::PasswordWork(error) => {
                AsterError::internal_error(format!("WebDAV password verification failed: {error}"))
            }
        })?;
    let CredentialOutcome::Accepted(accepted) = outcome else {
        return Ok(false);
    };
    match verifier
        .admit(accepted, &WebdavLogins { state })
        .await
        .map_err(|error| match error {
            aster_forge_auth::credentials::CredentialError::Lookup(error) => error,
            aster_forge_auth::credentials::CredentialError::PasswordWork(error) => {
                AsterError::internal_error(format!("WebDAV credential admission failed: {error}"))
            }
        })? {
        Admission::Admitted(_) => Ok(true),
        Admission::Refused(_) => Ok(false),
    }
}

/// 从 WebDAV 请求头提取并认证用户
///
/// 支持：
/// 1. `Authorization: Basic base64(username:password)` — 查 webdav_accounts 表
pub(crate) async fn authenticate_webdav(
    request: &actix_web::HttpRequest,
    state: &(impl SharedRuntimeState + Sync),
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
    state: &(impl SharedRuntimeState + Sync),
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
        .check_ip(request, state.cache().clone(), state.clock().time_source())
        .await
        .map_err(|retry_after| WebdavAuthError::RateLimited { retry_after })?;

    // Forge's verifier checks the password with its runtime dummy hash, exact identifier rules and
    // the shared login backoff (keyed by identifier and client source, rechecked after hashing);
    // admission holds every product check (disabled account/owner, workspace grant) before any
    // hash and replaces an outdated hash only after admission (fenced on the old hash).
    let source = protection.client_address(request).await;
    let verifier = state.account_kernel().webdav_credentials();
    let outcome = verifier
        .verify(
            CredentialAttempt {
                identifier: username,
                password,
                source,
            },
            |identifier: &ExactIdentifier| {
                let key = identifier.login_key().to_owned();
                let db = state.writer_db().clone();
                async move {
                    let row = webdav_account_repo::find_by_username(&db, &key).await?;
                    Ok::<Option<WebdavLoginAccount>, AsterError>(
                        row.map(|model| WebdavLoginAccount { model }),
                    )
                }
            },
        )
        .await
        .map_err(|error| match error {
            aster_forge_auth::credentials::CredentialError::Lookup(error) => error,
            aster_forge_auth::credentials::CredentialError::PasswordWork(error) => {
                AsterError::internal_error(format!("WebDAV password verification failed: {error}"))
            }
        })?;
    let accepted = match outcome {
        CredentialOutcome::Accepted(accepted) => accepted,
        CredentialOutcome::Rejected(rejection) => {
            tracing::debug!(
                reason = rejection.reason().as_str(),
                "webdav login rejected by credential verification"
            );
            return Err(AsterError::auth_invalid_credentials("invalid WebDAV credentials").into());
        }
        CredentialOutcome::Backoff {
            retry_after_seconds,
        } => {
            return Err(WebdavAuthError::RateLimited {
                retry_after: retry_after_seconds.max(1),
            });
        }
    };
    let admitted = match verifier
        .admit(accepted, &WebdavLogins { state })
        .await
        .map_err(|error| match error {
            aster_forge_auth::credentials::CredentialError::Lookup(error) => error,
            aster_forge_auth::credentials::CredentialError::PasswordWork(error) => {
                AsterError::internal_error(format!("WebDAV credential admission failed: {error}"))
            }
        })? {
        Admission::Admitted(admitted) => admitted.into_account(),
        Admission::Refused(refusal) => {
            tracing::debug!(?refusal, "webdav login refused by admission");
            return Err(AsterError::auth_invalid_credentials("invalid WebDAV credentials").into());
        }
    };
    // Reload after a possible fenced hash replacement to cache the current verifier fingerprint.
    let account = webdav_account_repo::find_by_id(state.writer_db(), admitted.model.id).await?;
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
    use aster_drive_model::entities::webdav_account;
    use aster_drive_model::types::UserStatus;
    use aster_forge_cache as cache;
    use aster_forge_cache::CacheConfig;
    use aster_forge_crypto::{
        PasswordHashPolicy, PasswordHashVerificationLimits, PasswordHashWorkFactor, hash_password,
    };
    use aster_forge_utils::net::TrustedProxies;
    use base64::Engine;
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
            account_kernel: forge_stores
                .account_kernel(
                    &db,
                    runtime_config.clone(),
                    Config::default(),
                    cache.clone(),
                    &outbox_dispatcher,
                )
                .await,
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
        let now = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        let user = crate::runtime::test_support::create_test_account(
            state,
            "webdavauth",
            "webdav-auth-user@example.com",
        )
        .await
        .expect("webdav auth test user should be created");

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

    #[actix_web::test]
    async fn default_network_trust_resolves_private_proxy_peer() {
        let protection = WebdavAuthProtection::new(
            &RateLimitTier::default(),
            crate::config::NetworkTrustConfig::default().trusted_proxies,
        );
        let private_peer = test::TestRequest::default()
            .peer_addr("10.0.0.5:12345".parse().unwrap())
            .insert_header(("X-Forwarded-For", "203.0.113.7"))
            .to_http_request();
        assert_eq!(
            protection.client_address(&private_peer).await.ip(),
            std::net::IpAddr::from([203, 0, 113, 7])
        );
        let public_peer = test::TestRequest::default()
            .peer_addr("203.0.113.4:12345".parse().unwrap())
            .insert_header(("X-Forwarded-For", "198.51.100.9"))
            .to_http_request();
        assert_eq!(
            protection.client_address(&public_peer).await.ip(),
            std::net::IpAddr::from([203, 0, 113, 4])
        );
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
        crate::services::user::account::update(
            &state,
            crate::services::user::account::UpdateUserInput {
                id: user_id,
                email_verified: None,
                role: None,
                status: Some(UserStatus::Disabled),
                must_change_password: None,
                storage_quota: None,
                policy_group_id: None,
            },
        )
        .await
        .expect("test actor should be disabled");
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
    async fn username_backoff_applies_before_password_verify_for_same_source() {
        let state = build_auth_test_state().await;
        let (username, _, _, _, _) = seed_webdav_account(&state).await;
        let protection = wide_protection();
        let peer = "198.51.100.10:12345";

        for password in ["wrong-one", "wrong-two", "wrong-three"] {
            assert!(matches!(
                authenticate_webdav(
                    &basic_request_with(&username, password, protection.clone(), peer),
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
                    "198.51.100.10:23456",
                ),
                &state,
            )
            .await,
            Err(WebdavAuthError::RateLimited { .. })
        ));
    }

    /// Four Basic Auth attempts from one source: whether each was rate limited.
    async fn backoff_transcript(
        state: &PrimaryAppState,
        username: &str,
        password: &str,
    ) -> Vec<bool> {
        let mut outcomes = Vec::new();
        for _ in 0..4 {
            let peer = "198.51.100.30:12345";
            let outcome = authenticate_webdav(
                &basic_request_with(username, password, wide_protection(), peer),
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

    /// Unknown usernames and wrong passwords are rejected alike and count toward the same
    /// per-source backoff; a disabled account with the right password fails admission without
    /// counting as a credential guess.
    #[actix_web::test]
    async fn unknown_and_wrong_credentials_count_toward_the_source_backoff_alike() {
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
            [false, false, false, false]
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
            [false, false, false, true]
        );
    }

    #[actix_web::test]
    async fn successful_authentication_clears_username_failure_state() {
        let state = build_auth_test_state().await;
        let (username, password, _, _, _) = seed_webdav_account(&state).await;
        let protection = wide_protection();
        let peer = "198.51.100.20:12345";

        for wrong_password in ["wrong-one", "wrong-two"] {
            assert!(matches!(
                authenticate_webdav(
                    &basic_request_with(&username, wrong_password, protection.clone(), peer),
                    &state,
                )
                .await,
                Err(WebdavAuthError::Rejected)
            ));
        }
        authenticate_webdav(
            &basic_request_with(&username, &password, protection.clone(), peer),
            &state,
        )
        .await
        .expect("correct password should clear failure state");
        invalidate_webdav_auth_for_username(&state, &username).await;

        assert!(matches!(
            authenticate_webdav(
                &basic_request_with(&username, "wrong-after-success", protection, peer),
                &state,
            )
            .await,
            Err(WebdavAuthError::Rejected)
        ));
    }

    #[actix_web::test]
    async fn disabled_ip_protection_still_uses_the_kernel_login_backoff() {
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

        let outcomes: Vec<bool> = {
            let mut outcomes = Vec::new();
            for index in 0..4 {
                let outcome = authenticate_webdav(
                    &basic_request_with(
                        &username,
                        &format!("wrong-{index}"),
                        protection.clone(),
                        "127.0.0.1:12345",
                    ),
                    &state,
                )
                .await;
                assert!(outcome.is_err());
                outcomes.push(matches!(outcome, Err(WebdavAuthError::RateLimited { .. })));
            }
            outcomes
        };
        assert_eq!(outcomes, [false, false, false, true]);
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
