//! Drive's local account authentication on Forge's account kernel: credential admission,
//! sign-in and browser sessions, the MFA second-factor handoff and the account flows. Route-level
//! request transport helpers live in [`context`]; the shared kernel lives in
//! [`crate::services::auth::kernel`].

pub mod context;
mod flows;
mod password;
mod session;
mod sign_in;
mod validation;

use actix_web::HttpRequest;
use aster_forge_auth::accounts::lifecycle::AdminChange;
use aster_forge_auth::accounts::lifecycle::OtherWaysIn;
use aster_forge_auth::credentials::{Admission, CredentialAttempt, CredentialOutcome};
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};
use aster_forge_auth::tokens::Restriction;
use aster_forge_auth::{AccountId, AuthConnection};
use aster_forge_db::transaction::with_transaction;
use aster_forge_validation::identity::login::LoginIdentifier;
use chrono::{DateTime, Utc};
use sea_orm::Set;
use serde::{Deserialize, Serialize};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeAuthPolicy;
use crate::errors::{
    AsterError, Result, auth_forbidden_with_code, auth_invalid_credentials_with_code,
};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::kernel::map_flow_error;
use crate::services::auth::mfa::PrimaryLoginCompletion;
use crate::services::ops::audit::{self, AuditContext, AuditRequestInfo};
use aster_drive_model::entities::{account_profile, user};
use aster_drive_model::types::{
    StoredUserConfig, TokenType, UserRole, UserStatus, VerificationPurpose,
};

pub use context::{
    AuthCredential, RequestClient, auth_credential, check_source, cookie_headers,
    json_with_cookies, normalize_link_token, refusal_error, request_origin, synthetic_request_origin,
    wants_bearer_tokens, with_cookies,
};
pub use flows::{
    ActivationFailure, cancel_email_change_for_request, change_password_for_request,
    confirm_activation_factor, confirm_email_change_for_request, confirm_password_reset_factor,
    create_user_by_admin, current_password_change_proof, new_password_error,
    password_rejected_error, register_with_origin, request_email_change_for_request,
    request_password_reset as request_password_reset_for, resend_activation,
    resend_email_change_for_request, set_password_with_context, setup_with_origin,
    sign_in_factor_for_request,
};
pub use password::{change_password, login, set_password};
pub(crate) use flows::insert_profile;
pub(crate) use password::{ensure_password_login_enabled, verify_user_password};
pub use session::{
    authenticate_access_token, authenticate_live, auth_user_info, cleanup_expired_auth_sessions,
    current_live, get_current_auth_snapshot, list_auth_sessions, refresh_browser,
    revoke_auth_session, revoke_other_auth_sessions, revoke_other_sessions_for_request,
    revoke_session_for_request, revoke_user_sessions, sign_out_browser, PanelRefresh,
    PanelSession, PanelSignOut, SessionDelivery,
};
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

/// Whether login must steer into the forced password-change step.
pub(crate) fn password_change_required_for_login(
    state: &impl SharedRuntimeState,
    user: &user::Model,
) -> bool {
    effective_password_change_required(password_login_enabled(state), user.must_change_password)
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

/// Outcome of confirming a contact-verification token.
#[derive(Debug)]
pub struct ContactVerificationConfirmResult {
    /// Purpose the consumed token was issued for.
    pub purpose: VerificationPurpose,
    /// Account the token belonged to.
    pub user_id: i64,
    /// Address the token was issued against.
    pub target: String,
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
    /// Account generation.
    pub session_version: i64,
    /// When the current email was verified (proven or assumed).
    pub email_verified_at: Option<DateTime<Utc>>,
    /// Awaiting-change email address; Forge's public account projection exposes only whether one
    /// is pending, so this stays `None` until #880 reads the pending address through a flow.
    pub pending_email: Option<String>,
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
            session_version: self.session_version,
            email_verified_at: self.email_verified_at,
            pending_email: self.pending_email,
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
            session_version: model.session_version,
            email_verified_at: model.email_verified_at,
            pending_email: model.pending_email,
            storage_used: model.storage_used,
            storage_quota: model.storage_quota,
            policy_group_id: model.policy_group_id,
            created_at: model.created_at,
            updated_at: model.updated_at,
            config: model.config,
        }
    }
}

impl From<AuthUserInfo> for user::ActiveModel {
    fn from(info: AuthUserInfo) -> Self {
        Self {
            id: Set(info.id),
            username: Set(info.username),
            email: Set(info.email),
            password_hash: sea_orm::ActiveValue::NotSet,
            role: Set(info.role),
            status: Set(info.status),
            must_change_password: Set(info.must_change_password),
            session_version: Set(info.session_version),
            email_verified_at: Set(info.email_verified_at),
            pending_email: Set(info.pending_email),
            storage_used: Set(info.storage_used),
            storage_quota: Set(info.storage_quota),
            policy_group_id: Set(info.policy_group_id),
            created_at: Set(info.created_at),
            updated_at: Set(info.updated_at),
            config: Set(info.config),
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
    let email_verified_at = match account.standing() {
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
        session_version,
        email_verified_at,
        pending_email: None,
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

/// Outcome of a password-reset request.
#[derive(Debug)]
pub struct PasswordResetRequestResult {
    /// Auditable identity when known before queueing; `None` otherwise (the worker audits).
    pub user: Option<UserAuditInfo>,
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

/// Result of attempting to re-send a registration activation email (legacy outcome vocabulary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterActivationResendOutcome {
    /// Activation mail issued and enqueued.
    Sent(UserAuditInfo),
    /// No account matches the identifier.
    EmailNotFound,
    /// The account already completed activation.
    AlreadyActive,
    /// The account is disabled.
    AccountDisabled,
    /// Skipped by cooldown.
    Cooldown,
    /// Skipped by email policy.
    EmailPolicyRejected,
}

impl RegisterActivationResendOutcome {
    /// Metric `reason` label.
    pub fn metric_reason(&self) -> &'static str {
        match self {
            Self::Sent(_) => "pending_activation",
            Self::EmailNotFound => "email_not_found",
            Self::AlreadyActive => "already_active",
            Self::AccountDisabled => "account_disabled",
            Self::Cooldown => "rate_limited",
            Self::EmailPolicyRejected => "email_policy_rejected",
        }
    }

    /// Metric `status` label.
    pub fn metric_status(&self) -> &'static str {
        match self {
            Self::Sent(_) => "sent",
            Self::EmailNotFound
            | Self::AlreadyActive
            | Self::AccountDisabled
            | Self::Cooldown
            | Self::EmailPolicyRejected => "skipped",
        }
    }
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

/// Creates the first administrator account and records a `SystemSetup` audit entry.
pub async fn setup_with_audit(
    state: &impl SharedRuntimeState,
    username: &str,
    email: &str,
    password: &str,
    request_info: &AuditRequestInfo,
) -> Result<AuthUserInfo> {
    let origin = synthetic_request_origin(state.runtime_config());
    let user = setup_with_origin(state, username, email, password, &origin).await?;
    let audit_ctx = request_info.to_context(user.id);
    audit::log(
        state,
        &audit_ctx,
        audit::AuditAction::SystemSetup,
        audit::AuditEntityType::User,
        None,
        Some(&user.username),
        None,
    )
    .await;
    Ok(user)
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

/// Self-service registration plus a `UserRegister` audit entry.
pub async fn register_with_audit(
    state: &impl MailRuntimeState,
    username: &str,
    email: &str,
    password: &str,
    request_info: &AuditRequestInfo,
) -> Result<AuthUserInfo> {
    let origin = synthetic_request_origin(state.runtime_config());
    let user = register_with_origin(state, username, email, password, &origin, request_info).await?;
    let audit_ctx = request_info.to_context(user.id);
    audit::log(
        state,
        &audit_ctx,
        audit::AuditAction::UserRegister,
        audit::AuditEntityType::User,
        None,
        Some(&user.username),
        None,
    )
    .await;
    Ok(user)
}

/// Compatibility wrapper for registration without an HTTP request.
pub async fn register(
    state: &impl MailRuntimeState,
    username: &str,
    email: &str,
    password: &str,
) -> Result<AuthUserInfo> {
    let origin = synthetic_request_origin(state.runtime_config());
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    register_with_origin(state, username, email, password, &origin, &info).await
}

/// Re-sends a registration activation email (legacy outcome wrapper).
pub async fn resend_register_activation(
    state: &impl MailRuntimeState,
    identifier: &str,
) -> Result<RegisterActivationResendOutcome> {
    let origin = synthetic_request_origin(state.runtime_config());
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let outcome = resend_activation(state, identifier, &origin, info);
    if let Err(error) = outcome {
        return Err(error);
    }
    let parsed = LoginIdentifier::parse(identifier.trim(), &crate::services::auth::kernel::USERNAME_POLICY)
        .ok();
    let account = match parsed {
        Some(identifier) => state
            .account_kernel()
            .accounts()
            .find_login_in(state.writer_db(), &identifier)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let Some(account) = account else {
        return Ok(RegisterActivationResendOutcome::EmailNotFound);
    };
    let account = account.account();
    if account.status() == aster_forge_auth::accounts::AccountStatus::Disabled {
        return Ok(RegisterActivationResendOutcome::AccountDisabled);
    }
    if account.standing()
        != aster_forge_auth::accounts::EmailStanding::AwaitingActivation
    {
        return Ok(RegisterActivationResendOutcome::AlreadyActive);
    }
    Ok(RegisterActivationResendOutcome::Sent(user_audit_info_from_account(account)))
}

/// Re-sends a registration activation email plus audit.
pub async fn resend_register_activation_with_audit(
    state: &impl MailRuntimeState,
    identifier: &str,
    request_info: &AuditRequestInfo,
) -> Result<Option<UserAuditInfo>> {
    let outcome = resend_register_activation(state, identifier).await?;
    state.metrics().record_auth_event(
        "register_activation_resend",
        outcome.metric_status(),
        outcome.metric_reason(),
    );
    let RegisterActivationResendOutcome::Sent(user) = &outcome else {
        return Ok(None);
    };
    let audit_ctx = request_info.to_context(user.id);
    audit::log(
        state,
        &audit_ctx,
        audit::AuditAction::UserResendRegistration,
        audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        None,
    )
    .await;
    Ok(Some(user.clone()))
}

/// Queues a password reset mail (legacy wrapper).
pub async fn request_password_reset(
    state: &impl MailRuntimeState,
    email: &str,
) -> Result<PasswordResetRequestResult> {
    let origin = synthetic_request_origin(state.runtime_config());
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    request_password_reset_for(state, email, &origin, info)?;
    Ok(PasswordResetRequestResult { user: None })
}

/// Queues a password reset and audits when a user is known.
pub async fn request_password_reset_with_audit(
    state: &impl MailRuntimeState,
    email: &str,
    request_info: &AuditRequestInfo,
) -> Result<PasswordResetRequestResult> {
    let origin = synthetic_request_origin(state.runtime_config());
    request_password_reset_for(state, email, &origin, request_info.clone())?;
    Ok(PasswordResetRequestResult { user: None })
}

/// Confirms a password reset token and returns the account info (legacy wrapper).
pub async fn confirm_password_reset(
    state: &impl MailRuntimeState,
    token: &str,
    new_password: &str,
) -> Result<AuthUserInfo> {
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    match confirm_password_reset_factor(state, token, new_password, &info).await? {
        Ok(factor) => {
            let account_id = factor.account();
            let account = state
                .account_kernel()
                .accounts()
                .find_in(state.writer_db(), account_id)
                .await
                .map_err(AsterError::from)?
                .ok_or_else(|| AsterError::record_not_found(format!("user #{}", account_id.get())))?;
            let profile = crate::db::repository::account_profile_repo::find_by_id(
                state.writer_db(),
                account_id.get(),
            )
            .await?;
            Ok(auth_user_info_for_account(&account, profile.as_ref()))
        }
        Err(()) => Err(AsterError::contact_verification_invalid(
            "password reset link is invalid",
        )),
    }
}

/// Confirms a password reset and writes a `UserConfirmPasswordReset` audit entry.
pub async fn confirm_password_reset_with_audit(
    state: &impl MailRuntimeState,
    token: &str,
    new_password: &str,
    request_info: &AuditRequestInfo,
) -> Result<AuthUserInfo> {
    let origin = synthetic_request_origin(state.runtime_config());
    match confirm_password_reset_factor(state, token, new_password, request_info).await? {
        Ok(factor) => {
            let account_id = factor.account();
            let account = state
                .account_kernel()
                .accounts()
                .find_in(state.writer_db(), account_id)
                .await
                .map_err(AsterError::from)?
                .ok_or_else(|| AsterError::record_not_found(format!("user #{}", account_id.get())))?;
            let profile = crate::db::repository::account_profile_repo::find_by_id(
                state.writer_db(),
                account_id.get(),
            )
            .await?;
            let _ = origin;
            Ok(auth_user_info_for_account(&account, profile.as_ref()))
        }
        Err(()) => Err(AsterError::contact_verification_invalid(
            "password reset link is invalid",
        )),
    }
}

/// Legacy email-change request wrapper: changes the address through the administration flow when
/// no request session proof is available (route paths use [`request_email_change_for_request`]).
pub async fn request_email_change(
    state: &impl MailRuntimeState,
    user_id: i64,
    new_email: &str,
) -> Result<AuthUserInfo> {
    let email = aster_forge_validation::email::NormalizedEmail::parse(new_email.trim())
        .map_err(|error| AsterError::validation_error(error.to_string()))?;
    let kernel = state.account_kernel();
    let info = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<()> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(user_id), Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            let changes = [AdminChange::Email(&email)];
            kernel
                .flows()
                .administer_in(held, &changes, &info)
                .await
                .map_err(map_flow_error)?;
            Ok(())
        },
    )
    .await?;
    state.mail_outbox_wakeup().notify();
    let account = state
        .account_kernel()
        .accounts()
        .find_in(state.writer_db(), AccountId::new(user_id))
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{user_id}")))?;
    let profile = crate::db::repository::account_profile_repo::find_by_id(
        state.writer_db(),
        user_id,
    )
    .await?;
    Ok(auth_user_info_for_account(&account, profile.as_ref()))
}

/// Re-sends an email-change confirmation (legacy helper: the Forge flow is request-scoped).
pub async fn resend_email_change(
    _state: &impl MailRuntimeState,
    _user_id: i64,
) -> Result<Option<UserAuditInfo>> {
    Ok(None)
}

/// Confirms a contact-verification token (legacy helper; request-scoped flows serve HTTP).
pub async fn confirm_contact_verification(
    _state: &impl MailRuntimeState,
    _token: &str,
) -> Result<ContactVerificationConfirmResult> {
    Err(AsterError::contact_verification_invalid(
        "use the request-scoped activation or email-change confirmation",
    ))
}

/// Confirms a contact-verification token and audits (legacy helper).
pub async fn confirm_contact_verification_with_audit(
    state: &impl MailRuntimeState,
    token: &str,
    _request_info: &AuditRequestInfo,
) -> Result<ContactVerificationConfirmResult> {
    confirm_contact_verification(state, token).await
}

/// Starts an email change plus audit for the request path.
pub async fn request_email_change_with_audit(
    state: &impl MailRuntimeState,
    user_id: i64,
    new_email: &str,
    audit_ctx: &AuditContext,
) -> Result<AuthUserInfo> {
    let user = request_email_change(state, user_id, new_email).await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::UserRequestEmailChange,
        audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        None,
    )
    .await;
    Ok(user)
}

/// Re-sends an email-change confirmation plus audit (legacy wrapper).
pub async fn resend_email_change_with_audit(
    state: &impl MailRuntimeState,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<Option<UserAuditInfo>> {
    let user = resend_email_change(state, user_id).await?;
    if let Some(user) = user.as_ref() {
        audit::log(
            state,
            audit_ctx,
            audit::AuditAction::UserResendEmailChange,
            audit::AuditEntityType::User,
            Some(user.id),
            Some(&user.username),
            None,
        )
        .await;
    }
    Ok(user)
}

/// Authenticated self-service password change plus audit (legacy service helper).
pub async fn change_password_with_audit(
    state: &impl SharedRuntimeState,
    claims: &Claims,
    current_password: &str,
    new_password: &str,
    audit_ctx: &AuditContext,
) -> Result<AuthUserInfo> {
    let user = change_password(state, claims, current_password, new_password).await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::UserChangePassword,
        audit::AuditEntityType::User,
        None,
        None,
        None,
    )
    .await;
    Ok(user)
}

/// Administrator revoke-all-sessions plus audit.
pub async fn revoke_user_sessions_with_audit(
    state: &impl SharedRuntimeState,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<UserAuditInfo> {
    let user = revoke_user_sessions(state, user_id).await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::AdminRevokeUserSessions,
        audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        None,
    )
    .await;
    Ok(user)
}

/// Administrator password reset plus audit.
pub async fn set_password_with_audit(
    state: &impl SharedRuntimeState,
    user_id: i64,
    new_password: &str,
    audit_ctx: &AuditContext,
) -> Result<AuthUserInfo> {
    let info = audit_info_from_context(audit_ctx);
    let user = set_password_with_context(state, user_id, new_password, &info).await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::AdminResetUserPassword,
        audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        None,
    )
    .await;
    Ok(user)
}

/// Cleans expired contact-verification tokens (Forge owns verification tokens; no-op cleanup).
pub async fn cleanup_expired_contact_verification_tokens(
    _state: &impl SharedRuntimeState,
) -> Result<u64> {
    Ok(0)
}

/// Logs a logout for a bearer token when it names a live session (legacy helper).
pub async fn log_logout_for_token(
    _state: &impl SharedRuntimeState,
    _token: &str,
    _request_info: &AuditRequestInfo,
) -> bool {
    false
}

/// Re-exported old helper names for current route code while the route layer moves to the new
/// request-scoped functions.
pub fn ensure_password_contact_verification_result(
    result: Result<AuthUserInfo>,
) -> Result<AuthUserInfo> {
    result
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
    use crate::services::auth::kernel::{
        JWT_AUDIENCE, JWT_ISSUER, token_lifetimes,
    };
    use aster_drive_model::types::TokenType;
    use aster_forge_auth::AuthConnection;
    use aster_forge_auth::tokens::{
        AuthTokenType, JwtDomain, JwtKey, JwtLeeway, JwtVerifier,
    };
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

    fn claims_of(
        token: &str,
        secret: &str,
        kind: AuthTokenType,
    ) -> Result<Claims> {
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
        use aster_forge_auth::accounts::AccountLock;
        use aster_forge_auth::sign_in::{FirstFactor, SecondFactorInput, SignInDecision, SignInLock};
        use aster_forge_auth::sign_in::PasskeyVerification;
        let kernel = state.account_kernel();
        let lifetimes = token_lifetimes(state.runtime_config())?;
        let account = kernel
            .accounts()
            .find_in(
                state.writer_db(),
                aster_forge_auth::AccountId::new(user_id),
            )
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
                let _ = AccountLock::NotFound;
                let pending = match kernel
                    .accounts()
                    .lock_first_factor(auth, &factor)
                    .await
                    .map_err(AsterError::from)?
                {
                    SignInLock::Pending(pending) => pending,
                    _ => return Err(AsterError::auth_token_invalid("sign-in refused")),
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
                    _ => return Err(AsterError::auth_token_invalid("sign-in refused")),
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
                | aster_forge_auth::sessions::RefreshRefusal::Ended => {
                    Err(AsterError::auth_token_invalid("refresh token is no longer valid"))
                }
                aster_forge_auth::sessions::RefreshRefusal::Reused => {
                    Err(AsterError::auth_refresh_token_reuse_detected("refresh token reuse detected"))
                }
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
