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
mod tests;
