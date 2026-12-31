//! Sign-in on Forge's account kernel: credential verification and admission, the first-factor
//! lock, the second-factor step (`MfaStore` + `SecondFactorBudget`, pending sign-in cookies),
//! session issuance through `BrowserSessions`, and the pending email-code step.

use std::time::Duration;

use actix_web::HttpRequest;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::lifecycle::Reason;
use aster_forge_auth::accounts::{Account, AccountStoreError};
use aster_forge_auth::cookies::{CookieHeaders, CookieIntent};
use aster_forge_auth::credentials::{
    Admission, CredentialAttempt, CredentialError, CredentialOutcome,
};
use aster_forge_auth::flows::EmailCodeSend;
use aster_forge_auth::mfa::MfaStoreError;
use aster_forge_auth::sessions::PENDING_SIGN_IN_LIFETIME;
use aster_forge_auth::sign_in::{
    ContinuedLock, FirstFactor, SecondFactorInput, SignInDecision, SignInLock,
};
use aster_forge_auth::tokens::TokenLifetimes;
use aster_forge_db::transaction::{with_transaction, with_transaction_effects};
use aster_forge_middleware::browser::BrowserHeaders;
use aster_forge_validation::identity::login::LoginIdentifier;

use super::context::{RequestClient, browser};
use super::session::{PanelSession, SessionDelivery, record_session_extras};
use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeEmailCodeLoginPolicy;
use crate::errors::{
    AsterError, Result, auth_forbidden_with_code, auth_invalid_credentials_with_code,
    auth_mfa_failed_with_code,
};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::kernel::{map_flow_error, token_lifetimes};
use crate::services::commit_effects::CommitEffects;
use crate::services::ops::audit::AuditRequestInfo;
use aster_drive_model::types::MfaMethod;

/// A pending sign-in waiting for its second factor, as the login response carries it.
pub struct PendingMfa {
    /// Account the pending sign-in belongs to.
    pub user_id: i64,
    /// Public pending sign-in id (not a credential).
    pub flow_token: String,
    /// Cookie intent carrying the secret token back to this browser.
    pub cookie: CookieIntent,
    /// Lifetime of the pending sign-in in seconds.
    pub expires_in: u64,
    /// Available second-factor methods.
    pub methods: Vec<MfaMethod>,
}

impl std::fmt::Debug for PendingMfa {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingMfa")
            .field("flow_token", &self.flow_token)
            .field("methods", &self.methods)
            .finish_non_exhaustive()
    }
}

/// Outcome of a password sign-in.
pub enum PasswordLoginOutcome {
    /// A session was issued.
    SignedIn(PanelSession),
    /// The first factor passed; a second factor is required.
    MfaRequired(PendingMfa),
    /// The identifier and client address are backing off.
    Backoff {
        /// Whole seconds until the next attempt.
        retry_after_seconds: u64,
    },
}

/// What a first factor relied on that the account's lock must find again before the sign-in
/// completes.
#[derive(Clone, Copy, Debug)]
pub enum FactorRecheck {
    /// Nothing besides the account (a password or an external provider: Forge checks the
    /// session version).
    Nothing,
    /// The passkey that signed: removing a passkey ends no session, so its row is read again under
    /// the account's lock.
    Passkey {
        /// The passkey row.
        passkey_id: i64,
    },
}

impl FactorRecheck {
    /// Whether what the factor relied on still belongs to `account_id` in this transaction.
    pub(crate) async fn holds(
        self,
        txn: &impl sea_orm::ConnectionTrait,
        account_id: i64,
    ) -> Result<bool> {
        match self {
            Self::Nothing => Ok(true),
            Self::Passkey { passkey_id } => {
                Ok(crate::db::repository::passkey_repo::find_by_id_for_user(
                    txn, passkey_id, account_id,
                )
                .await?
                .is_some())
            }
        }
    }
}

/// Outcome of a first-factor completion (password, passkey, external callback).
pub enum FactorCompletion {
    /// A session was issued.
    SignedIn(PanelSession),
    /// A second factor is required.
    MfaRequired(PendingMfa),
    /// The account may not sign in.
    Refused,
}

/// Result of verifying a pending sign-in's second factor.
pub enum MfaVerifyOutcome {
    /// Signed in: a session was issued.
    SignedIn(PanelSession),
    /// The code was wrong, malformed, replayed or missing.
    Rejected,
    /// The attempt budget is spent.
    Limited {
        /// Whole seconds until the next attempt.
        retry_after_seconds: u64,
    },
    /// The pending sign-in is gone, expired, or no longer allowed; clear its cookie.
    SignInAgain {
        /// Cookie clearing the pending sign-in.
        clear: CookieIntent,
    },
    /// No pending sign-in cookie was presented.
    Missing,
}

/// Result of sending a sign-in email code.
pub enum EmailCodeOutcome {
    /// A code was mailed, valid for `expires_in` seconds.
    Sent {
        /// Code lifetime in seconds.
        expires_in: u64,
        /// Seconds until another code may be sent.
        resend_after: u64,
    },
    /// The allowance is used up.
    Limited {
        /// Whole seconds until the next code may be sent.
        retry_after_seconds: u64,
    },
    /// Email codes are not a second factor of this account.
    NotOffered,
    /// The pending sign-in ended or its attempts are used up.
    SignInAgain {
        /// Cookie clearing the pending sign-in, when one was presented.
        clear: Option<CookieIntent>,
    },
    /// No pending sign-in cookie was presented.
    Missing,
}

pub(super) fn mfa_error(error: MfaStoreError) -> AsterError {
    AsterError::database_operation(format!("MFA operation failed: {error}"))
}

fn credential_error(error: CredentialError<AccountStoreError>) -> AsterError {
    match error {
        CredentialError::Lookup(error) => AsterError::from(error),
        CredentialError::PasswordWork(error) => {
            AsterError::internal_error(format!("password verification failed: {error}"))
        }
    }
}

fn access_review_pending() -> AsterError {
    auth_forbidden_with_code(
        ApiErrorCode::AuthAccessReviewPending,
        "finish the account review in the session you reset the password in, or reset it again",
    )
}

/// Verifies a password and runs Forge's admission (backoff, lookup, hash, rehash, refusal).
pub async fn password_first_factor<S: SharedRuntimeState>(
    state: &S,
    identifier: &str,
    password: &str,
    client: &RequestClient,
) -> Result<std::result::Result<FirstFactor, u64>> {
    let kernel = state.account_kernel();
    let outcome = kernel
        .credentials()
        .verify(
            CredentialAttempt {
                identifier,
                password,
                source: client.address,
            },
            |identifier: &LoginIdentifier| {
                let identifier = identifier.clone();
                let (accounts, db) = (kernel.accounts().clone(), state.writer_db().clone());
                async move { accounts.find_login_in(&db, &identifier).await }
            },
        )
        .await
        .map_err(credential_error)?;
    let accepted = match outcome {
        CredentialOutcome::Accepted(accepted) => accepted,
        CredentialOutcome::Rejected(_) => {
            return Err(AsterError::auth_invalid_credentials("Invalid Credentials"));
        }
        CredentialOutcome::Backoff {
            retry_after_seconds,
        } => return Ok(Err(retry_after_seconds)),
    };
    let admission = kernel
        .credentials()
        .admit(accepted, kernel.accounts())
        .await
        .map_err(credential_error)?;
    match admission {
        Admission::Admitted(admitted) => Ok(Ok(FirstFactor::password(&admitted))),
        Admission::Refused(Reason::AccessReviewInProgress) => Err(access_review_pending()),
        Admission::Refused(_) => Err(AsterError::auth_invalid_credentials("Invalid Credentials")),
    }
}

/// Available second-factor methods for `account`.
async fn available_methods<S: SharedRuntimeState>(
    state: &S,
    account: &Account,
) -> Result<Vec<MfaMethod>> {
    let status = state
        .account_kernel()
        .mfa()
        .status(account.id())
        .await
        .map_err(mfa_error)?;
    let totp_enabled = status.totp_enabled_at.is_some();
    let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(state.runtime_config());
    let mail_ready =
        crate::config::mail::runtime_mail_settings(state.runtime_config()).is_configured();
    let standing_ok = matches!(
        account.standing(),
        aster_forge_auth::accounts::EmailStanding::Assumed
            | aster_forge_auth::accounts::EmailStanding::Proven { .. }
    );
    let email_available = standing_ok
        && policy.enabled
        && mail_ready
        && (!totp_enabled || policy.allow_totp_fallback);
    let mut methods = Vec::new();
    if totp_enabled {
        methods.push(MfaMethod::Totp);
        if status.recovery_codes_remaining > 0 {
            methods.push(MfaMethod::RecoveryCode);
        }
    }
    if email_available {
        methods.push(MfaMethod::EmailCode);
    }
    Ok(methods)
}

enum FirstFactorAttempt {
    Completed(aster_forge_auth::sessions::IssuedSession),
    Needed {
        flow_token: String,
        cookie: CookieIntent,
        account: Account,
    },
    Refused,
    Limited(Duration),
}

async fn step_first_factor<S: SharedRuntimeState>(
    state: &S,
    factor: &FirstFactor,
    recheck: FactorRecheck,
    input: SecondFactorInput<'_>,
    lifetimes: TokenLifetimes,
    client: &RequestClient,
    context: &AuditRequestInfo,
) -> Result<FirstFactorAttempt> {
    let kernel = state.account_kernel();
    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<FirstFactorAttempt> {
            let pending = match kernel
                .accounts()
                .lock_first_factor(auth, factor)
                .await
                .map_err(AsterError::from)?
            {
                SignInLock::Pending(pending) => pending,
                SignInLock::AccessReviewInProgress => return Err(access_review_pending()),
                SignInLock::Refused => return Ok(FirstFactorAttempt::Refused),
            };
            if !recheck
                .holds(&pending.auth().transaction(), pending.account().id().get())
                .await?
            {
                return Ok(FirstFactorAttempt::Refused);
            }
            let account = pending.account().clone();
            let email_codes = kernel
                .flows()
                .email_codes_in(&pending, context)
                .await
                .map_err(map_flow_error)?;
            let decision = kernel
                .mfa()
                .second_factor_in(pending, input, kernel.mfa_login_budget(), &email_codes)
                .await
                .map_err(mfa_error)?;
            match decision {
                SignInDecision::Completed(signed_in) => {
                    let (held, issued) = kernel
                        .sessions()
                        .issue_in(signed_in, lifetimes)
                        .await
                        .map_err(AsterError::from)?;
                    record_session_extras(
                        &held.auth().transaction(),
                        issued.session().as_str(),
                        client,
                        held.locked_at(),
                    )
                    .await?;
                    Ok(FirstFactorAttempt::Completed(issued))
                }
                SignInDecision::SecondFactorNeeded(token) => Ok(FirstFactorAttempt::Needed {
                    flow_token: token.id().to_owned(),
                    cookie: token.cookie(),
                    account,
                }),
                SignInDecision::Rejected => Ok(FirstFactorAttempt::Refused),
                SignInDecision::Limited { retry_after } => {
                    Ok(FirstFactorAttempt::Limited(retry_after))
                }
                SignInDecision::SignInAgain(()) => Ok(FirstFactorAttempt::Refused),
            }
        },
    )
    .await
}

/// Completes a first factor (no code yet) and issues or starts a pending session.
pub async fn complete_first_factor<S: SharedRuntimeState>(
    state: &S,
    factor: &FirstFactor,
    recheck: FactorRecheck,
    delivery: SessionDelivery,
    client: &RequestClient,
    context: &AuditRequestInfo,
) -> Result<FactorCompletion> {
    let lifetimes = token_lifetimes(state.runtime_config())?;
    match step_first_factor(
        state,
        factor,
        recheck,
        SecondFactorInput::None,
        lifetimes,
        client,
        context,
    )
    .await?
    {
        FirstFactorAttempt::Completed(issued) => Ok(FactorCompletion::SignedIn(
            PanelSession::issue(state, delivery, issued, lifetimes)?,
        )),
        FirstFactorAttempt::Needed {
            flow_token,
            cookie,
            account,
        } => {
            let methods = available_methods(state, &account).await?;
            Ok(FactorCompletion::MfaRequired(PendingMfa {
                user_id: account.id().get(),
                flow_token,
                cookie,
                expires_in: PENDING_SIGN_IN_LIFETIME.as_secs(),
                methods,
            }))
        }
        FirstFactorAttempt::Refused => Ok(FactorCompletion::Refused),
        FirstFactorAttempt::Limited(retry_after) => Err(AsterError::rate_limited(format!(
            "too many attempts; retry in {} seconds",
            retry_after.as_secs().max(1)
        ))
        .with_retry_after(retry_after.as_secs().max(1))),
    }
}

/// Password sign-in: verify/admit, then complete or start a second factor.
pub async fn sign_in_with_password<S: SharedRuntimeState>(
    state: &S,
    identifier: &str,
    password: &str,
    delivery: SessionDelivery,
    client: &RequestClient,
    context: &AuditRequestInfo,
) -> Result<PasswordLoginOutcome> {
    super::password::ensure_password_login_enabled(state)?;
    let factor = match password_first_factor(state, identifier, password, client).await? {
        Ok(factor) => factor,
        Err(retry_after_seconds) => {
            return Ok(PasswordLoginOutcome::Backoff {
                retry_after_seconds,
            });
        }
    };
    match complete_first_factor(
        state,
        &factor,
        FactorRecheck::Nothing,
        delivery,
        client,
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

fn flow_span(token: &str) -> &str {
    crate::services::auth::local::context::normalize_link_token(token)
}

/// Continues a pending sign-in from the request's pending-sign-in cookie with `input`.
pub async fn verify_pending_second_factor<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    method: MfaMethod,
    code: &str,
    delivery: SessionDelivery,
    context: &AuditRequestInfo,
) -> Result<MfaVerifyOutcome> {
    let lifetimes = token_lifetimes(state.runtime_config())?;
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    let browser_sessions = browser(state);
    let kernel = state.account_kernel();
    let found = {
        let request = headers.request();
        let transport = browser_sessions.transport(&request);
        let cookies = CookieHeaders::new(request.cookie_headers, transport);
        kernel
            .sessions()
            .find_pending(cookies)
            .await
            .map_err(AsterError::from)?
    };
    let Some(found) = found else {
        return Ok(MfaVerifyOutcome::Missing);
    };
    let client = RequestClient::of(req)?;
    let input = match method {
        MfaMethod::Totp => SecondFactorInput::Totp(flow_span(code)),
        MfaMethod::RecoveryCode => SecondFactorInput::RecoveryCode(flow_span(code)),
        MfaMethod::EmailCode => SecondFactorInput::EmailCode(flow_span(code)),
    };
    enum Attempt {
        Completed(
            aster_forge_auth::sessions::IssuedSession,
            Vec<aster_forge_auth::cookies::CookieIntent>,
        ),
        Rejected,
        Limited(Duration),
        Again(CookieIntent),
    }
    let attempt = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Attempt> {
            let pending = match kernel
                .accounts()
                .continue_sign_in(auth, &found)
                .await
                .map_err(AsterError::from)?
            {
                ContinuedLock::Pending(pending) => pending,
                ContinuedLock::SignInAgain(clear) => return Ok(Attempt::Again(clear)),
            };
            let email_codes = kernel
                .flows()
                .email_codes_in(&pending, context)
                .await
                .map_err(map_flow_error)?;
            let decision = kernel
                .mfa()
                .second_factor_in(pending, input, kernel.mfa_login_budget(), &email_codes)
                .await
                .map_err(mfa_error)?;
            match decision {
                SignInDecision::Completed(answered) => {
                    let aster_forge_auth::cookies::Answered {
                        answer: signed_in,
                        cookies,
                    } = answered;
                    let (held, issued) = kernel
                        .sessions()
                        .issue_in(signed_in, lifetimes)
                        .await
                        .map_err(AsterError::from)?;
                    record_session_extras(
                        &held.auth().transaction(),
                        issued.session().as_str(),
                        &client,
                        held.locked_at(),
                    )
                    .await?;
                    Ok(Attempt::Completed(issued, cookies))
                }
                SignInDecision::Rejected => Ok(Attempt::Rejected),
                SignInDecision::Limited { retry_after } => Ok(Attempt::Limited(retry_after)),
                SignInDecision::SecondFactorNeeded(()) => Ok(Attempt::Rejected),
                SignInDecision::SignInAgain(clear) => Ok(Attempt::Again(clear)),
            }
        },
    )
    .await?;
    match attempt {
        Attempt::Completed(issued, extra_cookies) => {
            let mut session = PanelSession::issue(state, delivery, issued, lifetimes)?;
            session.push_cookies(extra_cookies);
            Ok(MfaVerifyOutcome::SignedIn(session))
        }
        Attempt::Rejected => Ok(MfaVerifyOutcome::Rejected),
        Attempt::Limited(retry_after) => Ok(MfaVerifyOutcome::Limited {
            retry_after_seconds: retry_after.as_secs().max(1),
        }),
        Attempt::Again(clear) => Ok(MfaVerifyOutcome::SignInAgain { clear }),
    }
}

/// Sends a login email code for the pending sign-in the request's cookie names.
pub async fn send_pending_email_code<S: MailRuntimeState>(
    state: &S,
    req: &HttpRequest,
    context: &AuditRequestInfo,
) -> Result<EmailCodeOutcome> {
    let headers = BrowserHeaders::from_actix(req)
        .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
    let browser_sessions = browser(state);
    let kernel = state.account_kernel();
    let found = {
        let request = headers.request();
        let transport = browser_sessions.transport(&request);
        let cookies = CookieHeaders::new(request.cookie_headers, transport);
        kernel
            .sessions()
            .find_pending(cookies)
            .await
            .map_err(AsterError::from)?
    };
    let Some(found) = found else {
        return Ok(EmailCodeOutcome::Missing);
    };
    enum Attempt {
        Sent(chrono::DateTime<chrono::Utc>),
        Limited(Duration),
        NotOffered,
        SignInAgain(Option<CookieIntent>),
    }
    let attempt = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        CommitEffects::new(state),
        async |auth, effects| -> Result<Attempt> {
            let pending = match kernel
                .accounts()
                .continue_sign_in(auth, &found)
                .await
                .map_err(AsterError::from)?
            {
                ContinuedLock::Pending(pending) => pending,
                ContinuedLock::SignInAgain(clear) => {
                    return Ok(Attempt::SignInAgain(Some(clear)));
                }
            };
            match kernel
                .flows()
                .send_email_code_in(pending, context, effects.mail_wake())
                .await
                .map_err(map_flow_error)?
            {
                EmailCodeSend::Sent { expires_at } => Ok(Attempt::Sent(expires_at)),
                EmailCodeSend::Limited { retry_after } => Ok(Attempt::Limited(retry_after)),
                EmailCodeSend::NotOffered => Ok(Attempt::NotOffered),
                EmailCodeSend::SignInAgain => Ok(Attempt::SignInAgain(None)),
            }
        },
    )
    .await?;
    match attempt {
        Attempt::Sent(expires_at) => {
            let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(state.runtime_config());
            let now = state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .map_err(|error| AsterError::internal_error(error.to_string()))?;
            let expires_in =
                u64::try_from(expires_at.signed_duration_since(now).num_seconds().max(0))
                    .unwrap_or(0);
            Ok(EmailCodeOutcome::Sent {
                expires_in,
                resend_after: policy.resend_cooldown_secs,
            })
        }
        Attempt::Limited(retry_after) => Ok(EmailCodeOutcome::Limited {
            retry_after_seconds: retry_after.as_secs().max(1),
        }),
        Attempt::NotOffered => Ok(EmailCodeOutcome::NotOffered),
        Attempt::SignInAgain(clear) => Ok(EmailCodeOutcome::SignInAgain { clear }),
    }
}

/// Maps an invitation/activation/passkey refusal to the stable MFA failure error.
pub fn mfa_invalid_flow() -> AsterError {
    auth_mfa_failed_with_code(ApiErrorCode::AuthMfaFlowInvalid, "MFA challenge is invalid")
}

/// Maps a wrong MFA code to the stable MFA failure error.
pub fn mfa_code_invalid() -> AsterError {
    auth_mfa_failed_with_code(ApiErrorCode::AuthMfaCodeInvalid, "MFA code is invalid")
}

/// Maps an invalid-credentials answer for `LoginStore` refusal tests.
pub fn invalid_credentials() -> AsterError {
    auth_invalid_credentials_with_code(ApiErrorCode::CredentialsFailed, "Invalid Credentials")
}

/// A passkey first factor from a verified assertion (Forge does not verify WebAuthn itself).
pub fn passkey_first_factor(account: &Account, user_verified: bool) -> FirstFactor {
    FirstFactor::passkey(
        account,
        if user_verified {
            aster_forge_auth::sign_in::PasskeyVerification::UserVerified
        } else {
            aster_forge_auth::sign_in::PasskeyVerification::PresenceOnly
        },
    )
}
