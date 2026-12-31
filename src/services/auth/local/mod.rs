//! Drive's local account authentication on Forge's account kernel: credential admission,
//! sign-in and browser sessions, the MFA second-factor handoff and the account flows. Route-level
//! request transport helpers live in [`context`]; the shared kernel lives in
//! [`crate::services::auth::kernel`].

pub mod context;
mod flows;
mod password;
mod reverify;
mod session;
mod sign_in;
mod validation;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::errors::Result;
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::ops::audit::{AuditContext, AuditRequestInfo};
use aster_drive_model::entities::{account_profile, user};
use aster_drive_model::types::{StoredUserConfig, TokenType, UserRole, UserStatus};

pub use context::{
    AuthCredential, RequestClient, auth_credential, check_source, cookie_headers,
    json_with_cookies, normalize_link_token, refusal_error, request_origin,
    synthetic_request_origin, wants_bearer_tokens, with_cookies,
};
pub(crate) use flows::insert_profile;
pub use flows::{
    ActivationFailure, RegisterOutcome, cancel_email_change_for_request,
    change_password_for_request, confirm_activation_factor, confirm_email_change_for_request,
    confirm_password_reset_factor, create_user_by_admin, current_password_change_proof,
    new_password_error, password_rejected_error, register_with_origin,
    request_email_change_for_request, request_password_reset as request_password_reset_for,
    resend_activation, resend_email_change_for_request, set_password_with_context,
    setup_with_origin, sign_in_factor_for_request,
};
pub(crate) use password::ensure_password_login_enabled;
pub use password::{change_password, login, set_password};
pub use reverify::{PasswordReverification, ReverifyCredential, reverify_for_request};
pub(crate) use reverify::{ReverifyMethod, ReverifyProof, confirm_in_place};
pub(crate) use session::restriction_error;
pub(crate) use session::session_proof_error;
pub use session::{
    AuthTokenStatus, PanelRefresh, PanelSession, PanelSignOut, SessionDelivery, auth_user_info,
    authenticate_access_token, authenticate_live, current_live, current_session_proof,
    finish_access_review_for_request, get_current_auth_snapshot, list_auth_sessions,
    refresh_browser, revoke_auth_session, revoke_other_auth_sessions,
    revoke_other_sessions_for_request, revoke_session_for_request, revoke_user_sessions,
    revoke_user_sessions_with_context, sign_out_browser,
};
pub(crate) use sign_in::FactorRecheck;
pub use sign_in::{
    EmailCodeOutcome, FactorCompletion, MfaVerifyOutcome, PasswordLoginOutcome, PendingMfa,
    complete_first_factor, invalid_credentials, mfa_code_invalid, mfa_invalid_flow,
    passkey_first_factor, password_first_factor, send_pending_email_code, sign_in_with_password,
    verify_pending_second_factor,
};
pub(crate) use validation::{validate_email, validate_password, validate_username};

/// Drive's session claim projection built from Forge's live session; routes use a handful of
/// fields while authorization itself reads Forge's session store on every request.
#[derive(Serialize, Deserialize, Clone)]
pub struct Claims {
    /// Stable Forge session identity (`sid`).
    pub sid: String,
    /// Public account id (the JWT subject).
    pub sub: String,
    /// Drive integer account identity, parsed from the Forge account row.
    pub user_id: i64,
    /// Account generation checked by Forge's live-session read.
    pub session_version: i64,
    /// Whether the session is restricted (password change or access review).
    pub password_change: bool,
    /// Refresh identity; absent for access credentials and omitted from Debug.
    pub jti: Option<String>,
    /// Verified credential purpose.
    pub token_type: TokenType,
    /// Access expiry (unix seconds).
    pub exp: usize,
    /// Issuance timestamp (unix seconds).
    pub iat: usize,
}

impl std::fmt::Debug for Claims {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Claims")
            .field("user_id", &self.user_id)
            .field("sid", &self.sid)
            .field("session_version", &self.session_version)
            .field("password_change", &self.password_change)
            .field("token_type", &self.token_type)
            .field("exp", &self.exp)
            .finish_non_exhaustive()
    }
}

/// Per-request account projection read from the writer DB.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct AuthSnapshot {
    /// Current account status.
    pub status: UserStatus,
    /// Account role from `account_profiles`.
    pub role: UserRole,
    /// Account generation.
    pub session_version: i64,
    /// Whether an administrator-forced password change is still outstanding.
    pub must_change_password: bool,
}

/// Same restriction evaluated on an [`AuthSnapshot`].
pub(crate) fn password_change_required_for_snapshot(
    state: &impl SharedRuntimeState,
    snapshot: AuthSnapshot,
) -> bool {
    effective_password_change_required(password_login_enabled(state), snapshot.must_change_password)
}

fn effective_password_change_required(
    password_login_enabled: bool,
    must_change_password: bool,
) -> bool {
    password_login_enabled && must_change_password
}

fn password_login_enabled(state: &impl SharedRuntimeState) -> bool {
    RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).password_login_enabled
}

/// Minimal account identity safe to embed in audit records and non-committal responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAuditInfo {
    /// Account primary key.
    pub id: i64,
    /// Account username.
    pub username: String,
}

/// One browser session of the current account, as listed by the session-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct AuthSessionInfo {
    /// Session identifier (`sid`).
    pub id: String,
    /// Whether this row belongs to the session that issued the request.
    pub is_current: bool,
    /// Client IP recorded at session creation, if any.
    pub ip_address: Option<String>,
    /// Client user agent recorded at session creation, if any.
    pub user_agent: Option<String>,
    /// When the session was created.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// Last authenticated activity seen for this session.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub last_seen_at: DateTime<Utc>,
    /// Refresh-window deadline.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
}

/// Full account profile returned to authenticated callers and admin user management.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUserInfo {
    /// Account primary key.
    pub id: i64,
    /// Unique account username.
    pub username: String,
    /// Current email address.
    pub email: String,
    /// Account role used for authorization.
    pub role: UserRole,
    /// Lifecycle status.
    pub status: UserStatus,
    /// Whether a forced password change is outstanding.
    pub must_change_password: bool,
    /// Whether the account has a local password. An account first created by an external
    /// provider starts without one and may set a first local password without proving a
    /// current one.
    pub has_password: bool,
    /// Account generation.
    pub session_version: i64,
    /// Who stands behind the current email address.
    pub email_standing: aster_drive_model::types::UserEmailStanding,
    /// When the current email was verified (proven or assumed).
    pub email_verified_at: Option<DateTime<Utc>>,
    /// Awaiting-change email address is pending confirmation (the address itself stays inside
    /// Forge's email-change flow and is never exposed here).
    pub email_change_pending: bool,
    /// Bytes currently attributed to the account.
    pub storage_used: i64,
    /// Byte cap enforced on uploads; negative values mean no explicit quota.
    pub storage_quota: i64,
    /// Policy group the account is bound to, if any.
    pub policy_group_id: Option<i64>,
    /// Account creation time.
    pub created_at: DateTime<Utc>,
    /// Last account mutation time.
    pub updated_at: DateTime<Utc>,
    /// Per-account stored configuration, if present.
    pub config: Option<StoredUserConfig>,
}

impl AuthUserInfo {
    /// Converts this projection into Drive's old internal `user` model shape for product code that
    /// still consumes it.
    #[must_use]
    pub fn into_user_model(self) -> user::Model {
        user::Model {
            id: self.id,
            username: self.username,
            email: self.email,
            password_hash: String::new(),
            role: self.role,
            status: self.status,
            must_change_password: self.must_change_password,
            has_password: self.has_password,
            session_version: self.session_version,
            email_standing: self.email_standing,
            email_verified_at: self.email_verified_at,
            pending_email: None,
            storage_used: self.storage_used,
            storage_quota: self.storage_quota,
            policy_group_id: self.policy_group_id,
            created_at: self.created_at,
            updated_at: self.updated_at,
            config: self.config,
        }
    }
}

impl From<user::Model> for AuthUserInfo {
    fn from(model: user::Model) -> Self {
        Self {
            id: model.id,
            username: model.username,
            email: model.email,
            role: model.role,
            status: model.status,
            must_change_password: model.must_change_password,
            has_password: model.has_password,
            session_version: model.session_version,
            email_standing: model.email_standing,
            email_verified_at: model.email_verified_at,
            email_change_pending: model.pending_email.is_some(),
            storage_used: model.storage_used,
            storage_quota: model.storage_quota,
            policy_group_id: model.policy_group_id,
            created_at: model.created_at,
            updated_at: model.updated_at,
            config: model.config,
        }
    }
}

/// Projects a Forge account and its product profile into Drive's [`AuthUserInfo`].
pub fn auth_user_info_for_account(
    account: &aster_forge_auth::accounts::Account,
    profile: Option<&account_profile::Model>,
) -> AuthUserInfo {
    let status = match account.status() {
        aster_forge_auth::accounts::AccountStatus::Active => UserStatus::Active,
        aster_forge_auth::accounts::AccountStatus::Disabled => UserStatus::Disabled,
    };
    let standing = account.standing();
    let email_standing = crate::db::repository::user_repo::user_email_standing(standing);
    let email_verified_at = match standing {
        aster_forge_auth::accounts::EmailStanding::Proven { at } => Some(at),
        aster_forge_auth::accounts::EmailStanding::Assumed => Some(account.created_at()),
        aster_forge_auth::accounts::EmailStanding::Unchecked
        | aster_forge_auth::accounts::EmailStanding::AwaitingActivation => None,
    };
    let session_version = i64::try_from(account.session_version().value()).unwrap_or(i64::MAX);
    AuthUserInfo {
        id: account.id().get(),
        username: account.username().to_owned(),
        email: account.email().to_owned(),
        role: profile.map_or(UserRole::User, |profile| profile.role),
        status,
        must_change_password: account.must_change_password(),
        has_password: account.has_password(),
        session_version,
        email_standing,
        email_verified_at,
        email_change_pending: account.has_pending_email(),
        storage_used: profile.map_or(0, |profile| profile.storage_used),
        storage_quota: profile.map_or(0, |profile| profile.storage_quota),
        policy_group_id: profile.and_then(|profile| profile.policy_group_id),
        created_at: profile.map_or_else(|| account.created_at(), |profile| profile.created_at),
        updated_at: profile.map_or_else(|| account.created_at(), |profile| profile.updated_at),
        config: profile.and_then(|profile| profile.config.clone()),
    }
}

/// Builds [`UserAuditInfo`] from a Forge account.
#[must_use]
pub fn user_audit_info_from_account(
    account: &aster_forge_auth::accounts::Account,
) -> UserAuditInfo {
    UserAuditInfo {
        id: account.id().get(),
        username: account.username().to_owned(),
    }
}

/// Builds a [`UserAuditInfo`] projection from a legacy user row.
pub fn user_audit_info(user: &user::Model) -> UserAuditInfo {
    UserAuditInfo {
        id: user.id,
        username: user.username.clone(),
    }
}

/// Whether the account's current email address has completed verification.
pub fn is_email_verified(user: &user::Model) -> bool {
    user.email_verified_at.is_some()
}

/// Session material issued after a completed password login (legacy service helper shape).
#[derive(Debug)]
pub struct LoginResult {
    /// Short-lived bearer token for API calls.
    pub access_token: String,
    /// Long-lived refresh token.
    pub refresh_token: String,
    /// Authenticated account primary key.
    pub user_id: i64,
    /// Whether the client must complete a forced password change before further use.
    pub password_change_required: bool,
}

/// Facade type re-exported here so existing service paths can keep their import.
pub use sign_in::PasswordLoginOutcome as BrowserPasswordLoginOutcome;

/// Builds the audit request info from an audit context.
#[must_use]
pub fn audit_info_from_context(ctx: &AuditContext) -> AuditRequestInfo {
    AuditRequestInfo {
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
    }
}

/// Compatibility wrapper for setup without an HTTP request.
pub async fn setup(
    state: &impl SharedRuntimeState,
    username: &str,
    email: &str,
    password: &str,
) -> Result<AuthUserInfo> {
    let origin = synthetic_request_origin(state.runtime_config());
    setup_with_origin(state, username, email, password, &origin).await
}

/// Compatibility wrapper for registration without an HTTP request.
pub async fn register(
    state: &impl MailRuntimeState,
    username: &str,
    email: &str,
    password: &str,
) -> Result<RegisterOutcome> {
    let origin = synthetic_request_origin(state.runtime_config());
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    register_with_origin(state, username, email, password, &origin, &info).await
}

/// Administrator revoke-all-sessions; the Forge administration flow writes
/// its `AdminRevokeUserSessions` audit entry in the same transaction.
pub async fn revoke_user_sessions_with_audit(
    state: &impl SharedRuntimeState,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<UserAuditInfo> {
    let info = audit_info_from_context(audit_ctx);
    revoke_user_sessions_with_context(state, user_id, &info).await
}

/// Administrator password reset; the Forge administration flow writes its
/// `AdminResetUserPassword` audit entry in the same transaction.
pub async fn set_password_with_audit(
    state: &impl SharedRuntimeState,
    user_id: i64,
    new_password: &str,
    audit_ctx: &AuditContext,
) -> Result<AuthUserInfo> {
    let info = audit_info_from_context(audit_ctx);
    set_password_with_context(state, user_id, new_password, &info).await
}

#[cfg(test)]
mod policy_tests {
    use super::effective_password_change_required;

    #[test]
    fn forced_password_change_is_ignored_when_password_login_is_disabled() {
        assert!(!effective_password_change_required(false, true));
        assert!(effective_password_change_required(true, true));
        assert!(!effective_password_change_required(true, false));
    }
}

/// Reports the system setup state used by the frontend auth screens.
pub async fn check_auth_state(
    state: &impl SharedRuntimeState,
) -> Result<crate::services::system_setup::SystemSetupStatus> {
    crate::services::system_setup::inspect(state.writer_db()).await
}

/// Test-only compatibility helpers kept under the `test-support` feature for integration tests
/// that inspect or mint Forge session tokens directly.
#[cfg(feature = "test-support")]
pub mod test_support {
    use super::{Claims, LoginResult};
    use crate::errors::{AsterError, Result};
    use crate::runtime::SharedRuntimeState;
    use crate::services::auth::kernel::{JWT_AUDIENCE, JWT_ISSUER, token_lifetimes};
    use aster_drive_model::types::TokenType;
    use aster_forge_auth::AuthConnection;
    use aster_forge_auth::tokens::{AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtVerifier};
    use aster_forge_db::transaction::with_transaction;
    use std::sync::Arc;

    fn verifier(secret: &str) -> Result<JwtVerifier> {
        let key = JwtKey::hmac(secret.as_bytes())
            .map_err(|error| AsterError::internal_error(format!("jwt key: {error}")))?;
        let domain = JwtDomain::new(JWT_ISSUER, JWT_AUDIENCE)
            .map_err(|error| AsterError::internal_error(format!("jwt domain: {error}")))?;
        Ok(JwtVerifier::new(
            key,
            domain,
            JwtLeeway::secs::<0>(),
            Arc::new(aster_forge_utils::time::SystemClock),
        ))
    }

    fn claims_of(token: &str, secret: &str, kind: AuthTokenType) -> Result<Claims> {
        let claims = verifier(secret)?
            .verify(token, kind)
            .map_err(|_| AsterError::auth_token_invalid("invalid token"))?
            .into_claims();
        Ok(Claims {
            sid: claims.sid.as_str().to_owned(),
            sub: claims.sub.to_string(),
            user_id: 0,
            session_version: i64::try_from(claims.session_version.value()).unwrap_or(i64::MAX),
            password_change: claims.restriction != aster_forge_auth::tokens::Restriction::None,
            jti: claims.jti.as_ref().map(|jti| jti.as_str().to_owned()),
            token_type: match claims.token_type {
                AuthTokenType::Access => TokenType::Access,
                AuthTokenType::Refresh => TokenType::Refresh,
            },
            exp: usize::try_from(claims.exp).unwrap_or(usize::MAX),
            iat: usize::try_from(claims.iat).unwrap_or(0),
        })
    }

    /// Verifies an access or refresh token with Drive's Forge JWT domain.
    pub fn verify_token(token: &str, secret: &str) -> Result<Claims> {
        claims_of(token, secret, AuthTokenType::Access)
            .or_else(|_| claims_of(token, secret, AuthTokenType::Refresh))
            .map_err(|_| AsterError::auth_token_invalid("invalid token"))
    }

    async fn issue_for_account<S: SharedRuntimeState>(
        state: &S,
        user_id: i64,
    ) -> Result<(String, String)> {
        use aster_forge_auth::sign_in::PasskeyVerification;
        use aster_forge_auth::sign_in::{
            FirstFactor, SecondFactorInput, SignInDecision, SignInLock,
        };
        let kernel = state.account_kernel();
        let lifetimes = token_lifetimes(state.runtime_config())?;
        let account = kernel
            .accounts()
            .find_in(state.writer_db(), aster_forge_auth::AccountId::new(user_id))
            .await
            .map_err(AsterError::from)?
            .ok_or_else(|| AsterError::record_not_found(format!("user #{user_id}")))?;
        let factor = FirstFactor::passkey(&account, PasskeyVerification::UserVerified);
        let context = crate::services::ops::audit::AuditRequestInfo {
            ip_address: None,
            user_agent: None,
        };
        let tokens = with_transaction(
            &AuthConnection::new(state.writer_db()),
            async |auth| -> Result<aster_forge_auth::tokens::AuthTokenPair> {
                let pending = match kernel
                    .accounts()
                    .lock_first_factor(auth, &factor)
                    .await
                    .map_err(AsterError::from)?
                {
                    SignInLock::Pending(pending) => pending,
                    SignInLock::Refused | SignInLock::AccessReviewInProgress => {
                        return Err(AsterError::auth_token_invalid("sign-in refused"));
                    }
                };
                let email_codes = kernel
                    .flows()
                    .email_codes_in(&pending, &context)
                    .await
                    .map_err(crate::services::auth::kernel::map_flow_error)?;
                let signed_in = match kernel
                    .mfa()
                    .second_factor_in(
                        pending,
                        SecondFactorInput::None,
                        kernel.mfa_login_budget(),
                        &email_codes,
                    )
                    .await
                    .map_err(|error| AsterError::internal_error(error.to_string()))?
                {
                    SignInDecision::Completed(signed_in) => signed_in,
                    SignInDecision::SecondFactorNeeded(_)
                    | SignInDecision::Rejected
                    | SignInDecision::Limited { .. }
                    | SignInDecision::SignInAgain(_) => {
                        return Err(AsterError::auth_token_invalid("sign-in refused"));
                    }
                };
                let (_held, issued) = kernel
                    .sessions()
                    .issue_in(signed_in, lifetimes)
                    .await
                    .map_err(AsterError::from)?;
                Ok(issued.into_tokens())
            },
        )
        .await?;
        Ok((tokens.access_token, tokens.refresh_token))
    }

    /// Test helper: issues a session for a user row and returns its token pair.
    pub async fn issue_tokens_for_user<S: SharedRuntimeState>(
        _db: &sea_orm::DatabaseConnection,
        state: &S,
        user: &aster_drive_model::entities::user::Model,
        _ip_address: Option<&str>,
        _user_agent: Option<&str>,
    ) -> Result<(String, String)> {
        issue_for_account(state, user.id).await
    }

    /// Test helper: issues a session for a user id and returns its token pair.
    pub async fn issue_tokens_for_session<S: SharedRuntimeState>(
        state: &S,
        user_id: i64,
        _session_version: i64,
        _ip_address: Option<&str>,
        _user_agent: Option<&str>,
    ) -> Result<(String, String)> {
        issue_for_account(state, user_id).await
    }

    /// Test helper: rotates a refresh token through Forge's session store.
    pub async fn refresh_tokens<S: SharedRuntimeState>(
        state: &S,
        refresh_token: &str,
        _ip_address: Option<&str>,
        _user_agent: Option<&str>,
    ) -> Result<LoginResult> {
        let lifetimes = token_lifetimes(state.runtime_config())?;
        match state
            .account_kernel()
            .sessions()
            .refresh(refresh_token, lifetimes)
            .await
            .map_err(AsterError::from)?
        {
            aster_forge_auth::sessions::Refresh::Rotated(issued) => {
                let tokens = issued.into_tokens();
                Ok(LoginResult {
                    access_token: tokens.access_token,
                    refresh_token: tokens.refresh_token,
                    user_id: 0,
                    password_change_required: false,
                })
            }
            aster_forge_auth::sessions::Refresh::Refused(reason) => match reason {
                aster_forge_auth::sessions::RefreshRefusal::Invalid
                | aster_forge_auth::sessions::RefreshRefusal::Ended => Err(
                    AsterError::auth_token_invalid("refresh token is no longer valid"),
                ),
                aster_forge_auth::sessions::RefreshRefusal::Reused => Err(
                    AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected"),
                ),
            },
        }
    }

    /// Test helper retained for old tests; revoking a refresh token by value is not supported by
    /// Forge's browser transport (sign-out revokes through the request's cookies).
    pub async fn revoke_refresh_token<S: SharedRuntimeState>(
        _state: &S,
        _token: &str,
    ) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(feature = "test-support")]
pub use test_support::{
    issue_tokens_for_session, issue_tokens_for_user, refresh_tokens, revoke_refresh_token,
    verify_token,
};
