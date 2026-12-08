//! Local password checks (#792): every path that accepts a password (web login, the password
//! change, linking an external identity by password, WebDAV Basic Auth) goes through one of
//! Forge's [`CredentialVerifier`]s, built once per process in the runtime config.
//!
//! The verifier fixes the order: the identifier is parsed (an unparsable one is rejected with no
//! lookup and no hash), the login failure backoff of the parsed identifier and the client source
//! is checked, the product's lookup runs, one hash is verified (a dummy made with the runtime
//! hash policy when there is no account), and only an accepted password hands the account back.
//! Account state (disabled, unactivated) is checked by the caller afterwards, so it is never
//! observable without the password.
//!
//! Both verifiers share one [`LoginBackoff`] (Forge's default schedule: from 3 failures in 15
//! minutes, 2 s doubling to 60 s), keyed by the parsed identifier and the client source (an IPv4
//! address or an IPv6 /64), so one source failing against an identifier never delays the owner
//! from another source. Account usernames and email addresses are separate identifiers, and
//! WebDAV account names live in their own namespace, so none of them share a bucket. The client
//! source is the address the trusted-proxy rules resolve, as for the per-IP limiter.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use aster_forge_auth::{
    CredentialAccount, CredentialError, CredentialVerifier, ExactIdentifier, IdentifierParser,
    LoginBackoff, LoginBackoffPolicy, PasswordHashRuntime,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use aster_forge_validation::login::LoginIdentifier;
use aster_forge_validation::username::UsernamePolicy;
use sea_orm::ConnectionTrait;

use aster_drive_model::entities::{user, webdav_account};

use crate::config::RateLimitConfig;
use crate::db::repository::{user_repo, webdav_account_repo};
use crate::errors::{AsterError, Result};
use crate::services::auth::local::USERNAME_POLICY;

/// Cache-key namespace of the login failure backoff. A persistence contract for in-flight
/// backoffs only: renaming it forgets them.
const LOGIN_BACKOFF_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.drive.login-backoff");
/// Namespace of WebDAV account names, keeping their backoff buckets apart from account
/// usernames that are spelled the same.
const WEBDAV_ACCOUNTS: ReverseDns = ReverseDns::new("com.astercosm.drive.webdav-account");

/// The process's credential verifiers, sharing one login backoff.
pub(crate) struct CredentialVerifiers {
    accounts: CredentialVerifier<UsernamePolicy>,
    webdav: CredentialVerifier<WebdavAccounts>,
}

impl CredentialVerifiers {
    /// Builds both verifiers; each hashes its dummy password once with `hasher`'s policy.
    ///
    /// # Errors
    /// An internal error when a dummy password cannot be hashed.
    pub(crate) async fn new(hasher: &PasswordHashRuntime, backoff: LoginBackoff) -> Result<Self> {
        let failed = |error: aster_forge_auth::PasswordWorkError| {
            AsterError::internal_error(format!("credential verifier: {error}"))
        };
        Ok(Self {
            accounts: CredentialVerifier::new(hasher.clone(), backoff.clone(), USERNAME_POLICY)
                .await
                .map_err(failed)?,
            webdav: CredentialVerifier::new(hasher.clone(), backoff, WebdavAccounts)
                .await
                .map_err(failed)?,
        })
    }

    /// The verifier of account passwords, by username or email address.
    pub(crate) const fn accounts(&self) -> &CredentialVerifier<UsernamePolicy> {
        &self.accounts
    }

    /// The verifier of WebDAV account passwords, by WebDAV account name.
    pub(crate) const fn webdav(&self) -> &CredentialVerifier<WebdavAccounts> {
        &self.webdav
    }
}

/// The login failure backoff of this deployment, on the shared cache, or a disabled one when
/// `[rate_limit] enabled` is off.
pub fn login_backoff(
    rate_limit: &RateLimitConfig,
    cache: Arc<dyn aster_forge_cache::CacheBackend>,
) -> LoginBackoff {
    if !rate_limit.enabled {
        return LoginBackoff::disabled();
    }
    // TODO(AF #443): take the process time source and build with `LoginBackoff::with_clock`, so
    // tests can drive the backoff with the same ManualClock as the stores.
    LoginBackoff::new(
        cache,
        LOGIN_BACKOFF_NAMESPACE.as_str(),
        LoginBackoffPolicy::default(),
    )
}

/// The client source an attempt is bucketed under: the client address resolved through the
/// trusted proxies (as recorded for audit), or the limiter's localhost bucket without one.
pub(crate) fn client_source(resolved_ip: Option<&str>) -> IpAddr {
    resolved_ip
        .and_then(|ip| ip.parse().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// WebDAV account names as Basic Auth submits them: the account-name rules
/// (`services::webdav::account::validate_username`), compared exactly.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WebdavAccounts;

impl IdentifierParser for WebdavAccounts {
    type Identifier = ExactIdentifier;

    fn parse_identifier(&self, submitted: &str) -> Option<ExactIdentifier> {
        crate::services::webdav::account::validate_username(submitted).ok()?;
        ExactIdentifier::new(WEBDAV_ACCOUNTS, submitted).ok()
    }
}

/// An account as the verifier sees it: the user row and the stored value the lookup matched.
pub(crate) struct LocalAccount {
    user: user::Model,
    login_key: String,
}

impl LocalAccount {
    /// The user row, owned.
    pub(crate) fn into_user(self) -> user::Model {
        self.user
    }
}

impl CredentialAccount for LocalAccount {
    fn login_key(&self) -> &str {
        &self.login_key
    }

    fn password_hash(&self) -> Option<&str> {
        Some(&self.user.password_hash)
    }
}

/// Finds the account an identifier names: by username for a username, by confirmed email for an
/// address. The login key is the stored column value.
pub(crate) async fn find_local_account<C: ConnectionTrait>(
    db: &C,
    identifier: &LoginIdentifier,
) -> Result<Option<LocalAccount>> {
    let user = match identifier {
        LoginIdentifier::Username(username) => {
            user_repo::find_by_username(db, username.as_str()).await?
        }
        LoginIdentifier::Email(email) => user_repo::find_by_email(db, email.as_str()).await?,
    };
    Ok(user.map(|user| {
        let login_key = match identifier {
            LoginIdentifier::Username(_) => user.username.clone(),
            LoginIdentifier::Email(_) => user.email.clone(),
        };
        LocalAccount { user, login_key }
    }))
}

/// A WebDAV account as the verifier sees it.
pub(crate) struct WebdavAccount(pub(crate) webdav_account::Model);

impl CredentialAccount for WebdavAccount {
    fn login_key(&self) -> &str {
        &self.0.username
    }

    fn password_hash(&self) -> Option<&str> {
        Some(&self.0.password_hash)
    }
}

/// Finds the WebDAV account a parsed name names.
pub(crate) async fn find_webdav_account(
    db: &sea_orm::DatabaseConnection,
    identifier: &ExactIdentifier,
) -> Result<Option<WebdavAccount>> {
    use aster_forge_auth::CredentialIdentifier as _;
    Ok(
        webdav_account_repo::find_by_username(db, identifier.login_key())
            .await?
            .map(WebdavAccount),
    )
}

/// Maps a verifier infrastructure failure: the lookup's own error, or an internal error when
/// password verification could not run.
pub(crate) fn credential_error(error: CredentialError<AsterError>) -> AsterError {
    match error {
        CredentialError::Lookup(error) => error,
        CredentialError::PasswordWork(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "password verification could not run"
            );
            AsterError::internal_error("credential verification failed")
        }
    }
}

/// The answer to an attempt the backoff refused.
pub(crate) fn backing_off(retry_after_seconds: u64) -> AsterError {
    AsterError::rate_limited(format!(
        "too many failed attempts, retry after {retry_after_seconds}s"
    ))
}
