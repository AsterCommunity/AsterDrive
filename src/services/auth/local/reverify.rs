//! "Confirm it's you" in a live session, on Forge's `AccountStore::reverify`: an operation that
//! needs a recent sign-in (adding a passkey, linking an external account, asking for a new email
//! address) answers `403 auth.recent_sign_in_required`; the user confirms with the account's password, a
//! TOTP code (when TOTP is active) or a passkey, and the same session counts as just signed in.
//! Nothing else changes: no session ends, no token or cookie is issued, and the client repeats
//! the operation.
//!
//! The live session is one factor already: an account with active TOTP confirms with a code
//! alone (or a passkey with user verification), never with a password alone; one without TOTP
//! confirms with a password or a passkey. A session that ended meanwhile answers `401
//! auth.sign_in_again`.

use std::time::Duration;

use actix_web::HttpRequest;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::sessions::SessionProof;
use aster_forge_auth::sign_in::{FirstFactor, ReverifyInput, ReverifyLock, SignInDecision};
use aster_forge_db::transaction::with_transaction;
use serde::Serialize;

use super::context::RequestClient;
use super::session::{current_live, session_proof_error};
use super::sign_in::{FactorRecheck, mfa_error, password_first_factor};
use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{
    AsterError, Result, auth_invalid_credentials_with_code, auth_mfa_failed_with_code,
    auth_sign_in_again,
};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::kernel::map_flow_error;
use crate::services::ops::audit::{self, AuditEntityType, AuditRequestInfo};

/// What the signed-in user gave to confirm their identity.
pub enum ReverifyCredential<'a> {
    /// The account's local password (accounts without active TOTP).
    Password(&'a str),
    /// A code from the account's active TOTP (accounts with TOTP).
    Totp(&'a str),
}

/// What a confirmation with the password ended with.
#[derive(Debug)]
pub enum PasswordReverification {
    /// The session counts as just signed in: repeat the operation.
    Confirmed,
    /// The name and client address are backing off; nothing was checked. Answer 429.
    Backoff {
        /// Whole seconds until the next attempt is admitted, for `Retry-After`.
        retry_after_seconds: u64,
    },
}

/// The input a confirmation in place gives Forge's second-factor step.
pub(crate) enum ReverifyProof<'a> {
    /// A first factor of the account (a password or a passkey with user verification).
    FirstFactor(&'a FirstFactor),
    /// A TOTP code.
    Totp(&'a str),
}

/// How the user confirmed, for the audit entry.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReverifyMethod {
    /// The account's password.
    Password,
    /// A code from the account's TOTP.
    Totp,
    /// One of the account's passkeys.
    Passkey {
        /// The passkey row.
        passkey_id: i64,
    },
}

#[derive(Serialize)]
struct ReverifyAuditDetails {
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    passkey_id: Option<i64>,
}

/// What the confirmation's transaction decided.
enum Confirmation {
    Confirmed,
    /// The factor is not this account's at its current version, or what it relied on is gone.
    Refused,
    /// The account's attempt budget is spent.
    Limited {
        retry_after: Duration,
    },
    /// The account has active TOTP and needs a code, not a password.
    SecondFactorNeeded,
    /// The session ended or the account may no longer sign in.
    SignInAgain,
}

/// Confirms the request's session with `credential`: a password through Forge's verifier with
/// its backoff and admission, or a TOTP code, then confirmed in place under the account's lock.
///
/// # Errors
///
/// `401 auth.credentials_failed` for a wrong factor, `401 auth.mfa_factor_required` when a password is
/// given while TOTP is active, `401 auth.sign_in_again` when the session ended meanwhile, and the
/// database or hash worker's error.
pub async fn reverify_for_request<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    credential: ReverifyCredential<'_>,
) -> Result<PasswordReverification> {
    let live = current_live(state, req).await?;
    let proof = SessionProof::new(&live).map_err(|error| {
        session_proof_error(error, "a restricted session cannot confirm it's you")
    })?;
    match credential {
        ReverifyCredential::Password(password) => {
            let client = RequestClient::of(req)?;
            let factor =
                match password_first_factor(state, live.account().username(), password, &client)
                    .await?
                {
                    Ok(factor) => factor,
                    Err(retry_after_seconds) => {
                        tracing::debug!(
                            retry_after_seconds,
                            reason = "backoff",
                            "auth reverify rejected"
                        );
                        return Ok(PasswordReverification::Backoff {
                            retry_after_seconds,
                        });
                    }
                };
            confirm_in_place(
                state,
                req,
                &proof,
                ReverifyProof::FirstFactor(&factor),
                FactorRecheck::Nothing,
                ReverifyMethod::Password,
            )
            .await?;
            tracing::debug!(
                user_id = proof.account().get(),
                "auth password reverify completed"
            );
            Ok(PasswordReverification::Confirmed)
        }
        ReverifyCredential::Totp(code) => {
            confirm_in_place(
                state,
                req,
                &proof,
                ReverifyProof::Totp(code),
                FactorRecheck::Nothing,
                ReverifyMethod::Totp,
            )
            .await?;
            tracing::debug!(
                user_id = proof.account().get(),
                "auth TOTP reverify completed"
            );
            Ok(PasswordReverification::Confirmed)
        }
    }
}

/// Confirms the session of `proof` with `input` in one transaction under the account's lock:
/// Forge checks the session is live, takes the factor (it must be this account's at its current
/// version), rechecks the passkey row when one signed, and writes the session's new sign-in
/// time. Audited as `user_reverify`.
///
/// # Errors
///
/// `401 auth.sign_in_again` when the session ended, `401 auth.credentials_failed` when the
/// factor is refused, `429` when the attempt budget is spent, and the database error.
pub(crate) async fn confirm_in_place<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
    proof: &SessionProof,
    input: ReverifyProof<'_>,
    recheck: FactorRecheck,
    method: ReverifyMethod,
) -> Result<()> {
    let kernel = state.account_kernel();
    let audit_info = AuditRequestInfo::from_request(req);
    let confirmation = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Confirmation> {
            let ReverifyLock::Pending(pending) = kernel
                .accounts()
                .reverify(auth, proof)
                .await
                .map_err(AsterError::from)?
            else {
                return Ok(Confirmation::SignInAgain);
            };
            if !recheck
                .holds(&pending.auth().transaction(), pending.account().id().get())
                .await?
            {
                return Ok(Confirmation::Refused);
            }
            let email_codes = kernel
                .flows()
                .email_codes_in(&pending, &audit_info)
                .await
                .map_err(map_flow_error)?;
            let reverify_input = match input {
                ReverifyProof::FirstFactor(factor) => ReverifyInput::FirstFactor(factor),
                ReverifyProof::Totp(code) => ReverifyInput::Totp(code),
            };
            match kernel
                .mfa()
                .second_factor_in(
                    pending,
                    reverify_input,
                    kernel.mfa_sensitive_budget(),
                    &email_codes,
                )
                .await
                .map_err(mfa_error)?
            {
                SignInDecision::Completed(reverified) => {
                    tracing::debug!(
                        signed_in_at = %reverified.signed_in_at(),
                        "session confirmed in place"
                    );
                    Ok(Confirmation::Confirmed)
                }
                SignInDecision::Rejected => Ok(Confirmation::Refused),
                SignInDecision::Limited { retry_after } => {
                    Ok(Confirmation::Limited { retry_after })
                }
                SignInDecision::SecondFactorNeeded(()) => Ok(Confirmation::SecondFactorNeeded),
                SignInDecision::SignInAgain(()) => Ok(Confirmation::SignInAgain),
            }
        },
    )
    .await?;
    match confirmation {
        Confirmation::Confirmed => {}
        Confirmation::Refused => {
            return Err(auth_invalid_credentials_with_code(
                ApiErrorCode::CredentialsFailed,
                "invalid credentials",
            ));
        }
        Confirmation::Limited { retry_after } => {
            let seconds = retry_after.as_secs().max(1);
            return Err(AsterError::rate_limited(format!(
                "too many attempts; retry in {seconds} seconds"
            ))
            .with_retry_after(seconds));
        }
        Confirmation::SecondFactorNeeded => {
            return Err(auth_mfa_failed_with_code(
                ApiErrorCode::AuthMfaFactorRequired,
                "a TOTP code is required to confirm it's you",
            ));
        }
        Confirmation::SignInAgain => {
            return Err(auth_sign_in_again("the session has ended; sign in again"));
        }
    }
    let (method_name, passkey_id) = match method {
        ReverifyMethod::Password => ("password", None),
        ReverifyMethod::Totp => ("totp", None),
        ReverifyMethod::Passkey { passkey_id } => ("passkey", Some(passkey_id)),
    };
    let ctx = audit_info.to_context(proof.account().get());
    audit::log_with_details(
        state,
        &ctx,
        audit::AuditAction::UserReverify,
        AuditEntityType::AuthSession,
        None,
        None,
        || {
            audit::details(ReverifyAuditDetails {
                method: method_name,
                passkey_id,
            })
        },
    )
    .await;
    Ok(())
}
