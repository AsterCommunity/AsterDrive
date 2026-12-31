//! Account flows on Forge's `AccountFlows`: first-run setup and self-service registration,
//! activation mail resend/confirmation, password reset, email change, own password change, and
//! administrator creation/password reset.

use actix_web::HttpRequest;
use aster_forge_auth::AccountId;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::lifecycle::{AdminChange, OtherWaysIn};
use aster_forge_auth::accounts::{Account, AccountStatus, Created, NewAccount};
use aster_forge_auth::credentials::{NewPasswordError, PasswordRejected};
use aster_forge_auth::flows::{
    Activation, AfterRegistration, EmailChangeCancel, EmailChangeConfirmation, EmailChangeRequest,
    NewRegistration, NewStanding, PasswordChange, PasswordChangeRequest, PasswordReset,
    Registration as ForgeRegistration, RegistrationMail, RequestRefused,
};
use aster_forge_auth::sessions::{Actor, AdminLock, PasswordChangeProof, Recency};
use aster_forge_auth::sign_in::{FirstFactor, ReverifyInput};
use aster_forge_db::transaction::{with_transaction, with_transaction_effects};
use aster_forge_validation::email::NormalizedEmail;
use sea_orm::Set;

use super::AuthUserInfo;
use super::auth_user_info_for_account;
use super::context::RequestClient;
use super::session::{PanelSession, SessionDelivery};
use super::sign_in::{FactorCompletion, PasswordLoginOutcome, complete_first_factor};
use crate::api::api_error_code::ApiErrorCode;
use crate::constants::USERNAME_POLICY;
use crate::db::repository::{account_profile_repo, system_initialization_repo};
use crate::errors::{
    AsterError, Result, auth_forbidden_with_code, auth_invalid_credentials_with_code,
    auth_mfa_failed_with_code, validation_error_with_code,
};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::kernel::{map_flow_error, token_lifetimes};
use crate::services::commit_effects::CommitEffects;
use crate::services::mail::{audit as mail_audit, template::MailTemplate};
use crate::services::ops::audit::AuditRequestInfo;
use aster_drive_model::entities::account_profile;
use aster_drive_model::types::{AvatarSource, StoredUserConfig, UserRole};
use aster_forge_utils::url::RequestOrigin;

/// Maps a Forge password-policy refusal to Drive's validation error.
#[must_use]
pub fn password_rejected_error(rejected: PasswordRejected, password: &str) -> AsterError {
    match rejected {
        PasswordRejected::Floor { min, max } => {
            if password.chars().count() < usize::try_from(min).unwrap_or(8) {
                AsterError::validation_error(format!("password must be at least {min} characters"))
            } else if password.chars().count() > usize::try_from(max).unwrap_or(128) {
                AsterError::validation_error(format!("password must be at most {max} characters"))
            } else {
                AsterError::validation_error(
                    "password must contain only printable ASCII characters",
                )
            }
        }
        PasswordRejected::Rule(violation) => {
            AsterError::validation_error(format!("password rejected: {}", violation.code()))
        }
    }
}

/// Maps a new-password hashing error to Drive's error type.
pub fn new_password_error(error: NewPasswordError, password: &str) -> AsterError {
    match error {
        NewPasswordError::Rejected(rejected) => password_rejected_error(rejected, password),
        NewPasswordError::Work(error) => {
            AsterError::internal_error(format!("password hashing failed: {error}"))
        }
    }
}

fn map_request_refused(error: RequestRefused) -> AsterError {
    match error {
        RequestRefused::Disabled => auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordLoginDisabled,
            "password login is disabled by administrator policy",
        ),
        RequestRefused::Malformed => AsterError::validation_error("the request is malformed"),
        RequestRefused::NoPublicOrigin => validation_error_with_code(
            ApiErrorCode::ConfigPublicSiteUrlRequired,
            "cannot build a link; configure public_site_url",
        ),
        RequestRefused::WorkerStopped => {
            AsterError::database_connection("the deferred mail worker is not running")
        }
        RequestRefused::Full => {
            AsterError::database_connection("the deferred mail queue is full; try again shortly")
        }
    }
}

fn parse_username(username: &str) -> Result<aster_forge_validation::identity::username::Username> {
    let trimmed = username.trim();
    super::validate_username(trimmed)?;
    USERNAME_POLICY
        .parse(trimmed)
        .map_err(|error| AsterError::validation_error(error.to_string()))
}

fn parse_email(email: &str) -> Result<NormalizedEmail> {
    super::validate_email(email)?;
    let normalized = super::validation::normalize_email(email)?;
    NormalizedEmail::parse(&normalized)
        .map_err(|error| AsterError::validation_error(error.to_string()))
}

fn username_taken() -> AsterError {
    validation_error_with_code(ApiErrorCode::AuthUsernameExists, "username already exists")
}

fn email_taken() -> AsterError {
    validation_error_with_code(ApiErrorCode::AuthEmailExists, "email already exists")
}

fn identifier_taken() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::AuthIdentifierExists,
        "username or email already exists",
    )
}

pub(crate) async fn insert_profile<
    C: sea_orm::ConnectionTrait + aster_forge_db::transaction::InTransaction,
>(
    db: &C,
    state: &impl SharedRuntimeState,
    account: &Account,
    role: UserRole,
    display_name: Option<&str>,
) -> Result<account_profile::Model> {
    let policy_group_id = crate::services::system_setup::configured_default_policy_group_id(db)
        .await
        .unwrap_or(None);
    let storage_quota = state
        .runtime_config()
        .get_i64("default_storage_quota")
        .unwrap_or(0);
    let now = account.created_at();
    account_profile_repo::create(
        db,
        account_profile::ActiveModel {
            id: Set(account.id().get()),
            role: Set(role),
            storage_used: Set(0),
            storage_quota: Set(storage_quota),
            policy_group_id: Set(policy_group_id),
            created_at: Set(now),
            updated_at: Set(now),
            config: Set(Option::<StoredUserConfig>::None),
            display_name: Set(display_name.map(str::to_owned)),
            wopi_user_info: Set(None),
            avatar_source: Set(AvatarSource::None),
            avatar_key: Set(None),
            avatar_version: Set(0),
        },
    )
    .await
}

async fn load_account<S: SharedRuntimeState>(state: &S, account_id: AccountId) -> Result<Account> {
    state
        .account_kernel()
        .accounts()
        .find_in(state.writer_db(), account_id)
        .await
        .map_err(AsterError::from)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{}", account_id.get())))
}

async fn load_info<S: SharedRuntimeState>(state: &S, account_id: i64) -> Result<AuthUserInfo> {
    let account = load_account(state, AccountId::new(account_id)).await?;
    let profile = account_profile_repo::find_by_id(state.writer_db(), account_id).await?;
    Ok(auth_user_info_for_account(&account, profile.as_ref()))
}

/// Creates the first administrator account, its profile row carrying the Admin role.
pub async fn setup_with_origin<S: SharedRuntimeState>(
    state: &S,
    username: &str,
    email: &str,
    password: &str,
    origin: &RequestOrigin,
) -> Result<AuthUserInfo> {
    if crate::services::system_setup::state(state.writer_db()).await?
        != crate::services::system_setup::SystemSetupState::NeedsAdmin
    {
        return Err(validation_error_with_code(
            ApiErrorCode::ValidationSystemAlreadyInitialized,
            "system already initialized",
        ));
    }
    let username = parse_username(username)?;
    let email = parse_email(email)?;
    let hash = state
        .account_kernel()
        .credentials()
        .hash_new_password(password)
        .await
        .map_err(|error| new_password_error(error, password))?;
    let kernel = state.account_kernel();
    let auth_policy =
        crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    let previous_policy = if auth_policy.password_login_enabled {
        None
    } else {
        let previous = crate::services::auth::kernel::flow_policy(state.runtime_config())?;
        let setup_policy = crate::services::auth::kernel::flow_policy_with_password_sign_in(
            state.runtime_config(),
            true,
        )?;
        kernel.flows().set_policy(setup_policy);
        Some(previous)
    };
    let result = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<AccountId> {
            let txn = auth.transaction();
            system_initialization_repo::acquire_setup_lock(state.system_config(), &txn).await?;
            if crate::services::system_setup::state(&txn).await?
                != crate::services::system_setup::SystemSetupState::NeedsAdmin
            {
                return Err(validation_error_with_code(
                    ApiErrorCode::ValidationSystemAlreadyInitialized,
                    "system already initialized",
                ));
            }
            let new = NewRegistration {
                username: &username,
                email: &email,
                password: &hash,
                standing: NewStanding::Assumed,
                request: origin,
            };
            match kernel
                .flows()
                .register_in(auth, new)
                .await
                .map_err(map_flow_error)?
            {
                ForgeRegistration::Created { created, .. } => {
                    let account = created.account().clone();
                    insert_profile(&txn, state, &account, UserRole::Admin, None).await?;
                    Ok(account.id())
                }
                ForgeRegistration::UsernameTaken => Err(username_taken()),
                ForgeRegistration::EmailTaken => Err(email_taken()),
                ForgeRegistration::AddressTaken(_) => Err(identifier_taken()),
            }
        },
    )
    .await;
    if let Some(previous) = previous_policy {
        kernel.flows().set_policy(previous);
    }
    let account_id = result?;
    let info = load_info(state, account_id.get()).await?;
    if let Some(group_id) = info.policy_group_id {
        state
            .policy_snapshot()
            .set_user_policy_group(info.id, group_id);
    }
    tracing::info!(
        user_id = info.id,
        "first user registered — granting admin role"
    );
    Ok(info)
}

/// What a self-service registration did.
#[derive(Debug)]
pub enum RegisterOutcome {
    /// An account was created: verified when activation is off, or awaiting activation when its
    /// activation mail is queued.
    Created(AuthUserInfo),
    /// Activation is on and a live account already has the address: no account was created, the
    /// owner's taken-address notice was queued, and the answer matches an awaiting-activation
    /// registration.
    AddressTaken,
}

/// Self-service registration on Forge's flows. With activation on, the response does not tell a
/// taken address from a free one and queues the activation mail (or the taken-address notice).
pub async fn register_with_origin<S: SharedRuntimeState>(
    state: &S,
    username: &str,
    email: &str,
    password: &str,
    origin: &RequestOrigin,
    context: &AuditRequestInfo,
) -> Result<RegisterOutcome> {
    crate::services::system_setup::require_ready(state.writer_db()).await?;
    let auth_policy =
        crate::config::auth_runtime::RuntimeAuthPolicy::from_runtime_config(state.runtime_config());
    if !auth_policy.allow_user_registration {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthRegistrationDisabled,
            "new user registration is disabled",
        ));
    }
    if !auth_policy.password_login_enabled {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordLoginDisabled,
            "password login is disabled by administrator policy",
        ));
    }
    let email_policy = crate::config::local_email_policy::LocalEmailPolicy::from_runtime_config(
        state.runtime_config(),
    );
    let email_parsed = parse_email(email)?;
    email_policy.check(email_parsed.as_str())?;
    let username_parsed = parse_username(username)?;
    let hash = state
        .account_kernel()
        .credentials()
        .hash_new_password(password)
        .await
        .map_err(|error| new_password_error(error, password))?;
    let kernel = state.account_kernel();
    enum Reg {
        Created {
            account_id: AccountId,
            then: AfterRegistration,
        },
        Taken(RegistrationMail),
        EmailTaken,
        UsernameTaken,
    }
    let outcome = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Reg> {
            let txn = auth.transaction();
            let first = !kernel
                .accounts()
                .any_ever_in(&txn)
                .await
                .map_err(AsterError::from)?;
            let (role, standing) = if first {
                (UserRole::Admin, NewStanding::Assumed)
            } else if auth_policy.register_activation_enabled {
                (UserRole::User, NewStanding::AwaitingActivation)
            } else {
                (UserRole::User, NewStanding::Assumed)
            };
            let new = NewRegistration {
                username: &username_parsed,
                email: &email_parsed,
                password: &hash,
                standing,
                request: origin,
            };
            match kernel
                .flows()
                .register_in(auth, new)
                .await
                .map_err(map_flow_error)?
            {
                ForgeRegistration::Created { created, then } => {
                    let account = created.account().clone();
                    insert_profile(&txn, state, &account, role, None).await?;
                    Ok(Reg::Created {
                        account_id: account.id(),
                        then,
                    })
                }
                ForgeRegistration::AddressTaken(mail) => Ok(Reg::Taken(mail)),
                ForgeRegistration::EmailTaken => Ok(Reg::EmailTaken),
                ForgeRegistration::UsernameTaken => Ok(Reg::UsernameTaken),
            }
        },
    )
    .await?;
    match outcome {
        Reg::Created { account_id, then } => {
            match then {
                AfterRegistration::Activation(mail) => {
                    if let Err(refused) = kernel
                        .flows()
                        .queue_registration_mail(mail, context.clone())
                    {
                        tracing::warn!(%refused, "registration activation mail was not queued");
                        audit_registration_mail_lost(
                            state,
                            context,
                            account_id.get(),
                            email_parsed.as_str(),
                            MailTemplate::RegisterActivation,
                            &refused,
                        )
                        .await;
                    }
                }
                AfterRegistration::SignIn(_) => {}
            }
            let info = load_info(state, account_id.get()).await?;
            if let Some(group_id) = info.policy_group_id {
                state
                    .policy_snapshot()
                    .set_user_policy_group(info.id, group_id);
            }
            Ok(RegisterOutcome::Created(info))
        }
        Reg::Taken(mail) => {
            // Best-effort like the activation mail: a refusal says nothing went out, not that
            // the registration failed, and the response stays "check your mail".
            if let Err(refused) = kernel
                .flows()
                .queue_registration_mail(mail, context.clone())
            {
                tracing::warn!(%refused, "taken-address notice was not queued");
                audit_registration_mail_lost(
                    state,
                    context,
                    0,
                    email_parsed.as_str(),
                    MailTemplate::AddressTaken,
                    &refused,
                )
                .await;
            }
            Ok(RegisterOutcome::AddressTaken)
        }
        Reg::EmailTaken => Err(email_taken()),
        Reg::UsernameTaken => Err(username_taken()),
    }
}

/// Records a registration mail the flows refused to queue: the registration itself committed,
/// so the account remains awaiting activation (or the address owner unnotified) and the audit
/// explains why nothing went out.
async fn audit_registration_mail_lost<S: SharedRuntimeState>(
    state: &S,
    context: &AuditRequestInfo,
    actor_user_id: i64,
    to_address: &str,
    template: MailTemplate,
    refused: &RequestRefused,
) {
    let error = refused.to_string();
    mail_audit::log_delivery_failed(
        state,
        mail_audit::MailAuditInput {
            actor_user_id,
            ip_address: context.ip_address.as_deref(),
            user_agent: context.user_agent.as_deref(),
            to_address,
            to_name: None,
            template_code: template.code().as_str(),
            subject: None,
            outbox_id: None,
            attempt_count: None,
            error: Some(&error),
            correlation_id: None,
        },
    )
    .await;
}

/// Queues an activation mail for the account named by `identifier`.
pub fn resend_activation<S: SharedRuntimeState>(
    state: &S,
    identifier: &str,
    origin: &RequestOrigin,
    context: AuditRequestInfo,
) -> Result<()> {
    state
        .account_kernel()
        .flows()
        .request_activation(identifier.trim(), origin, context)
        .map_err(map_request_refused)
}

/// Queues a password reset mail for `email`.
pub fn request_password_reset<S: SharedRuntimeState>(
    state: &S,
    email: &str,
    origin: &RequestOrigin,
    context: AuditRequestInfo,
) -> Result<()> {
    state
        .account_kernel()
        .flows()
        .request_password_reset(email.trim(), origin, context)
        .map_err(map_request_refused)
}

/// Confirms a password reset with its mailed link, setting the new password and returning the
/// reset's first factor (which signs in restricted to the access review).
pub async fn confirm_password_reset_factor<S: SharedRuntimeState>(
    state: &S,
    token: &str,
    new_password: &str,
    context: &AuditRequestInfo,
) -> Result<std::result::Result<FirstFactor, ()>> {
    let secret = super::context::normalize_link_token(token);
    match state
        .account_kernel()
        .flows()
        .confirm_password_reset(secret, new_password, context)
        .await
        .map_err(map_flow_error)?
    {
        PasswordReset::Reset(done) => Ok(Ok(done.first_factor())),
        PasswordReset::LinkNotValid => Ok(Err(())),
        PasswordReset::PasswordRejected(rejected) => {
            Err(password_rejected_error(rejected, new_password))
        }
    }
}

/// Confirms an activation link with the account's password and returns its first factor.
pub async fn confirm_activation_factor<S: SharedRuntimeState>(
    state: &S,
    token: &str,
    password: &str,
    client: &RequestClient,
    context: &AuditRequestInfo,
) -> Result<std::result::Result<FirstFactor, ActivationFailure>> {
    let secret = super::context::normalize_link_token(token);
    match state
        .account_kernel()
        .flows()
        .confirm_activation(secret, password, client.address, context)
        .await
        .map_err(map_flow_error)?
    {
        Activation::Activated(factor) => Ok(Ok(factor)),
        Activation::LinkNotValid => Ok(Err(ActivationFailure::LinkNotValid)),
        Activation::WrongPassword => Ok(Err(ActivationFailure::WrongPassword)),
        Activation::Backoff { retry_after } => Ok(Err(ActivationFailure::Backoff(
            retry_after.as_secs().max(1),
        ))),
        Activation::ActivatedSignInAnotherWay => Ok(Err(ActivationFailure::SignInAnotherWay)),
    }
}

/// Why an activation could not complete.
#[derive(Debug, Clone, Copy)]
pub enum ActivationFailure {
    /// Dead, expired, used or mismatched link.
    LinkNotValid,
    /// The password did not match.
    WrongPassword,
    /// The sign-in backoff refused the attempt.
    Backoff(u64),
    /// The account activated but password sign-in is off.
    SignInAnotherWay,
}

/// Requests an email change for the signed-in session of `req`.
pub async fn request_email_change_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    new_email: &str,
    context: &AuditRequestInfo,
) -> Result<EmailChangeRequest> {
    let live = super::session::current_live(state, req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        super::session_proof_error(
            error,
            "a restricted session cannot change the email address",
        )
    })?;
    let normalized = NormalizedEmail::parse(new_email.trim())
        .map_err(|error| AsterError::validation_error(error.to_string()))?;
    crate::config::local_email_policy::LocalEmailPolicy::from_runtime_config(
        state.runtime_config(),
    )
    .check(normalized.as_str())?;
    let origin = super::context::request_origin(req)?;
    state
        .account_kernel()
        .flows()
        .request_email_change(&proof, normalized.as_str(), &origin, context)
        .await
        .map_err(map_flow_error)
}

/// Resends the pending email change confirmation.
pub async fn resend_email_change_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    context: &AuditRequestInfo,
) -> Result<EmailChangeRequest> {
    let live = super::session::current_live(state, req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        super::session_proof_error(
            error,
            "a restricted session cannot change the email address",
        )
    })?;
    let origin = super::context::request_origin(req)?;
    state
        .account_kernel()
        .flows()
        .resend_email_change(&proof, &origin, context)
        .await
        .map_err(map_flow_error)
}

/// Cancels the pending email change.
pub async fn cancel_email_change_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    context: &AuditRequestInfo,
) -> Result<EmailChangeCancel> {
    let live = super::session::current_live(state, req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        super::session_proof_error(
            error,
            "a restricted session cannot change the email address",
        )
    })?;
    state
        .account_kernel()
        .flows()
        .cancel_email_change(&proof, context)
        .await
        .map_err(map_flow_error)
}

/// Confirms an email change with its mailed link, in the signed-in request's session.
pub async fn confirm_email_change_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    token: &str,
    context: &AuditRequestInfo,
) -> Result<EmailChangeConfirmation> {
    let live = super::session::current_live(state, req).await?;
    let proof = aster_forge_auth::sessions::SessionProof::new(&live).map_err(|error| {
        super::session_proof_error(
            error,
            "a restricted session cannot change the email address",
        )
    })?;
    let secret = super::context::normalize_link_token(token);
    state
        .account_kernel()
        .flows()
        .confirm_email_change(secret, &proof, context)
        .await
        .map_err(map_flow_error)
}

/// Changes the signed-in user's own password through Forge's flow, returning the continuation
/// session (cookies or body tokens according to `delivery`).
pub async fn change_password_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    current_password: Option<&str>,
    new_password: &str,
    second_factor_code: Option<&str>,
    delivery: SessionDelivery,
    context: &AuditRequestInfo,
) -> Result<PanelSession> {
    let live = super::session::current_live(state, req).await?;
    let proof = PasswordChangeProof::new(&live).map_err(|error| {
        super::session_proof_error(error, "a restricted session cannot change the password")
    })?;
    let client = RequestClient::of(req)?;
    let lifetimes = token_lifetimes(state.runtime_config())?;
    let kernel = state.account_kernel();
    let second_factor = second_factor_code
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(ReverifyInput::Totp);
    let request = PasswordChangeRequest {
        proof: &proof,
        current: current_password,
        new: new_password,
        source: client.address,
        second_factor,
        budget: kernel.mfa_sensitive_budget(),
    };
    match kernel
        .flows()
        .change_password(kernel.sessions(), request, lifetimes, context)
        .await
        .map_err(map_flow_error)?
    {
        PasswordChange::Changed(issued) => PanelSession::issue(state, delivery, issued, lifetimes),
        PasswordChange::WrongPassword => Err(auth_invalid_credentials_with_code(
            ApiErrorCode::CredentialsFailed,
            "wrong password",
        )),
        PasswordChange::Backoff { retry_after } => {
            let secs = retry_after.as_secs().max(1);
            Err(
                AsterError::rate_limited(format!("too many attempts; retry in {secs} seconds"))
                    .with_retry_after(secs),
            )
        }
        PasswordChange::SamePassword => Err(AsterError::validation_error(
            "new password must be different from current password",
        )),
        PasswordChange::PasswordRejected(rejected) => {
            Err(password_rejected_error(rejected, new_password))
        }
        PasswordChange::SignInAgain => Err(crate::errors::auth_sign_in_again(
            "sign in again to change your password",
        )),
        PasswordChange::CurrentPasswordRequired => Err(validation_error_with_code(
            ApiErrorCode::AuthCurrentPasswordRequired,
            "current password is required",
        )),
        PasswordChange::SecondFactorNeeded => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFactorRequired,
            "a second-factor code is required",
        )),
        PasswordChange::WrongSecondFactor => Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaCodeInvalid,
            "the second-factor code is invalid",
        )),
    }
}

/// Completes an administrator's password reset (or forced password change) through Forge's
/// administration flow. The password becomes the account's and every session ends.
pub async fn set_password_with_context<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
    new_password: &str,
    context: &AuditRequestInfo,
) -> Result<AuthUserInfo> {
    let hash = state
        .account_kernel()
        .credentials()
        .hash_new_password(new_password)
        .await
        .map_err(|error| new_password_error(error, new_password))?;
    let kernel = state.account_kernel();
    let changes = [
        AdminChange::TemporaryPassword(&hash, OtherWaysIn::Keep),
        AdminChange::PasswordChange(
            aster_forge_auth::accounts::lifecycle::PasswordChangeDue::Waived,
        ),
    ];
    let refused = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        CommitEffects::new(state),
        async |auth, effects| -> Result<bool> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(user_id), Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            let administered = kernel
                .flows()
                .administer_in(held, &changes, context, effects.mail_wake())
                .await
                .map_err(map_flow_error)?;
            match administered.outcome() {
                aster_forge_auth::flows::AdminOutcome::Done
                | aster_forge_auth::flows::AdminOutcome::NothingToDo => Ok(false),
                aster_forge_auth::flows::AdminOutcome::Refused => Ok(true),
                other @ aster_forge_auth::flows::AdminOutcome::UsernameTaken
                | other @ aster_forge_auth::flows::AdminOutcome::EmailTaken
                | other @ aster_forge_auth::flows::AdminOutcome::AwaitsActivation => {
                    Err(AsterError::validation_error(format!(
                        "password reset refused: {}",
                        other.as_str()
                    )))
                }
            }
        },
    )
    .await?;
    if refused {
        return Err(AsterError::validation_error(
            "password reset is refused for this account",
        ));
    }
    load_info(state, user_id).await
}

/// Creates a normal user account as an administrator through Forge's administration flow.
pub async fn create_user_by_admin<S: SharedRuntimeState>(
    state: &S,
    username: &str,
    email: &str,
    password: &str,
    must_change_password: bool,
) -> Result<AuthUserInfo> {
    let username = parse_username(username)?;
    let email = parse_email(email)?;
    let hash = state
        .account_kernel()
        .credentials()
        .hash_new_password(password)
        .await
        .map_err(|error| new_password_error(error, password))?;
    let kernel = state.account_kernel();
    let context = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let account_id = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Option<AccountId>> {
            let new = NewAccount {
                username: &username,
                email: &email,
                password: &hash,
                must_change_password,
                status: AccountStatus::Active,
            };
            match kernel
                .flows()
                .create_account_in(auth, &Actor::Offline, new, Recency::Any, &context)
                .await
                .map_err(map_flow_error)?
            {
                Created::Held(created) => {
                    let account = created.account().clone();
                    let txn = created.auth().transaction();
                    insert_profile(&txn, state, &account, UserRole::User, None).await?;
                    Ok(Some(account.id()))
                }
                Created::UsernameTaken => Err(username_taken()),
                Created::EmailTaken(_) => Err(email_taken()),
                Created::Refused => Ok(None),
                Created::SignInAgain => Err(crate::errors::auth_sign_in_again(
                    "administrator session ended",
                )),
            }
        },
    )
    .await?
    .ok_or_else(|| AsterError::auth_forbidden("administrator may not create accounts"))?;
    let info = load_info(state, account_id.get()).await?;
    if let Some(group_id) = info.policy_group_id {
        state
            .policy_snapshot()
            .set_user_policy_group(info.id, group_id);
    }
    Ok(info)
}

/// Resolves the current password-change proof of the signed-in request.
pub async fn current_password_change_proof<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<PasswordChangeProof> {
    let live = super::session::current_live(state, req).await?;
    PasswordChangeProof::new(&live).map_err(|error| {
        super::session_proof_error(error, "a restricted session cannot change the password")
    })
}

/// Signs in a freshly created or activated first factor through the standard path.
pub async fn sign_in_factor_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    factor: &FirstFactor,
    delivery: SessionDelivery,
    context: &AuditRequestInfo,
) -> Result<PasswordLoginOutcome> {
    let client = RequestClient::of(req)?;
    match complete_first_factor(
        state,
        factor,
        super::sign_in::FactorRecheck::Nothing,
        delivery,
        &client,
        context,
    )
    .await?
    {
        FactorCompletion::SignedIn(session) => Ok(PasswordLoginOutcome::SignedIn(session)),
        FactorCompletion::MfaRequired(pending) => Ok(PasswordLoginOutcome::MfaRequired(pending)),
        FactorCompletion::Refused => {
            Err(AsterError::auth_invalid_credentials("Invalid Credentials"))
        }
    }
}
