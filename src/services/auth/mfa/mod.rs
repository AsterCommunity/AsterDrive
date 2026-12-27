//! Second factors on Forge's MFA store: TOTP enrollment, recovery codes, the sign-in
//! second-factor step (through the pending sign-in) and the administrator's MFA reset.
//!
//! Forge's public projection has one persistent TOTP factor per account and no per-factor row
//! id; the legacy `mfa_factors` import is tracked under Forge #1000/#1015 and Drive #970, so this
//! module only manages the Forge-owned tables. Existing Drive tables stay untouched until the
//! Forge import lands.

mod crypto;
pub mod legacy;
pub mod totp;

use actix_web::HttpRequest;
use aster_forge_auth::{AuthConnection, SessionId};
use aster_forge_auth::accounts::{AccountLock, AccountStoreError};
use aster_forge_auth::cookies::CookieHeaders;
use aster_forge_auth::credentials::PasswordWorkError;
use aster_forge_auth::mfa::{
    DEFAULT_RECOVERY_CODES, MfaStoreError, SecondFactorOutcome, TOTP_ENROLLMENT_TTL,
};
use aster_forge_auth::sessions::{
    HeldSession, Recency, SessionLock, SessionProof,
};
use aster_forge_auth::sign_in::{ReverifyInput, ReverifyLock, SignInDecision};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::with_transaction;
use aster_forge_middleware::browser::BrowserHeaders;
use chrono::{DateTime, Utc};
use sea_orm::{IntoActiveModel, Set};
use serde::{Deserialize, Serialize};

use aster_drive_model::entities::account_profile;
use aster_drive_model::types::{MfaMethod, MfaPersistentFactorMethod};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::branding;
use crate::db::repository::account_profile_repo;
use crate::errors::{
    AsterError, Result, auth_forbidden_with_code, auth_mfa_failed_with_code,
};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::kernel::map_flow_error;
use crate::services::auth::local::{
    self, MfaVerifyOutcome, RequestClient, SessionDelivery, check_source,
    verify_pending_second_factor,
};
use crate::services::ops::audit::{self, AuditContext};

pub use self::legacy::migrate_legacy_mfa_envelopes;

/// Outcome of a verified first factor: session material, or a pending MFA challenge to answer.
#[derive(Debug)]
pub enum PrimaryLoginCompletion {
    /// No second factor configured; tokens were issued and the session is live.
    Authenticated(local::LoginResult),
    /// Second factor required; complete the login through the MFA challenge endpoints.
    MfaRequired(MfaChallengeStart),
}

/// Browser proof bound to an external-association MFA flow (legacy shape kept for API
/// compatibility; Forge's pending sign-in cookie owns browser binding now).
pub struct MfaBrowserBinding {
    /// Raw browser-proof token.
    pub secret: String,
}

impl std::fmt::Debug for MfaBrowserBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("MfaBrowserBinding { .. }")
    }
}

impl Clone for MfaBrowserBinding {
    fn clone(&self) -> Self {
        Self {
            secret: self.secret.clone(),
        }
    }
}

/// Pending MFA challenge returned to the client after a validated first factor.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaChallengeStart {
    /// Account being authenticated; never serialized to the client.
    #[serde(skip_serializing)]
    pub user_id: i64,
    /// Public pending sign-in id; the secret travels in the pending-sign-in cookie.
    pub flow_token: String,
    /// Lifetime of the pending sign-in in seconds.
    pub expires_in: u64,
    /// Second-factor methods available for this login.
    pub methods: Vec<MfaMethod>,
    /// Browser proof for external-association flows (legacy, skipped).
    #[serde(skip)]
    pub browser_binding: Option<MfaBrowserBinding>,
}

/// Result of submitting a second-factor verification (legacy response type).
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaChallengeVerifyResponse {
    /// Verification outcome label.
    pub status: &'static str,
    /// Remaining challenge lifetime in seconds.
    pub expires_in: u64,
}

/// Second-factor answer to a pending MFA login challenge.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaChallengeVerifyRequest {
    /// Public pending sign-in id (optional in the cookie transport; the cookie carries the secret).
    #[serde(default)]
    pub flow_token: String,
    /// Second-factor method the code was produced with.
    pub method: MfaChallengeMethod,
    /// Verifier code: TOTP digits, recovery code, or emailed login code.
    pub code: String,
}

/// Request to mail a login code for a pending MFA challenge.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaEmailCodeSendRequest {
    /// Public pending sign-in id (optional; the cookie carries the secret).
    #[serde(default)]
    pub flow_token: String,
}

/// Lifetime parameters of a freshly mailed login code.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaEmailCodeSendResponse {
    /// Code validity window in seconds.
    pub expires_in: u64,
    /// Seconds to wait before another code may be requested.
    pub resend_after: u64,
}

/// Second-factor method selector on the MFA challenge wire format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    schema(as = MfaChallengeRequestMethod)
)]
#[serde(rename_all = "snake_case")]
pub enum MfaChallengeMethod {
    /// Time-based one-time code from an enrolled authenticator.
    Totp,
    /// Single-use recovery code.
    RecoveryCode,
    /// One-time code mailed to the verified address for this login.
    EmailCode,
}

impl From<MfaMethod> for MfaChallengeMethod {
    fn from(value: MfaMethod) -> Self {
        match value {
            MfaMethod::Totp => Self::Totp,
            MfaMethod::RecoveryCode => Self::RecoveryCode,
            MfaMethod::EmailCode => Self::EmailCode,
        }
    }
}

impl From<MfaChallengeMethod> for MfaMethod {
    fn from(value: MfaChallengeMethod) -> MfaMethod {
        match value {
            MfaChallengeMethod::Totp => MfaMethod::Totp,
            MfaChallengeMethod::RecoveryCode => MfaMethod::RecoveryCode,
            MfaChallengeMethod::EmailCode => MfaMethod::EmailCode,
        }
    }
}

/// MFA enrollment summary served to the self-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaStatus {
    /// Whether TOTP is enrolled for the account.
    pub enabled: bool,
    /// Enrolled persistent factors; challenge-only methods are never listed here.
    pub factors: Vec<MfaFactorInfo>,
    /// Unused recovery codes left on the account.
    pub recovery_codes_remaining: u64,
}

/// One enrolled persistent MFA factor, as surfaced by the self-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaFactorInfo {
    /// Factor identifier (Forge keys one TOTP factor by account id).
    pub id: i64,
    /// Persisted method (always TOTP).
    pub method: MfaPersistentFactorMethod,
    /// Display name.
    pub name: String,
    /// When the factor became active.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub enabled_at: DateTime<Utc>,
    /// Last successful verification; Forge does not expose it, so `None`.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub last_used_at: Option<DateTime<Utc>>,
}

/// Response of starting TOTP enrollment: enrollment material.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TotpSetupStartResponse {
    /// Opaque setup marker; the staged secret lives on the account's factor row.
    pub flow_token: String,
    /// Setup-flow lifetime in seconds.
    pub expires_in: u64,
    /// Generated secret, base32-encoded without padding.
    pub secret: String,
    /// Ready-to-scan `otpauth://` URI for authenticator apps.
    pub otpauth_uri: String,
}

/// Request that completes TOTP enrollment by proving possession of the enrolled secret.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TotpSetupFinishRequest {
    /// Setup-flow marker returned by the start call (the staged secret is on the account).
    #[serde(default)]
    pub flow_token: String,
    /// Current TOTP code generated from the enrolled secret.
    pub code: String,
    /// Optional display name; defaults to "Authenticator app".
    pub name: Option<String>,
}

/// Response of a completed TOTP enrollment.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TotpSetupFinishResponse {
    /// Newly enrolled persistent factor.
    pub factor: MfaFactorInfo,
    /// Fresh recovery codes; the only time they are returned in full.
    pub recovery_codes: Vec<String>,
}

/// Second-factor confirmation payload required by sensitive MFA operations.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaSensitiveActionRequest {
    /// Second-factor confirmation: a TOTP code; `None` always fails.
    pub code: Option<String>,
}

fn now_utc(state: &impl SharedRuntimeState) -> Result<DateTime<Utc>> {
    state
        .clock()
        .now_unlocked(WaitBound::NoLock)
        .map_err(|error| AsterError::internal_error(error.to_string()))
}

fn mfa_error(error: MfaStoreError) -> AsterError {
    AsterError::database_operation(format!("MFA operation failed: {error}"))
}

fn password_work_error(error: PasswordWorkError) -> AsterError {
    AsterError::internal_error(format!("password work failed: {error}"))
}

fn account_error(error: AccountStoreError) -> AsterError {
    AsterError::from(error)
}

fn invalid_code() -> AsterError {
    auth_mfa_failed_with_code(ApiErrorCode::AuthMfaCodeInvalid, "invalid MFA code")
}

fn factor_required() -> AsterError {
    auth_mfa_failed_with_code(
        ApiErrorCode::AuthMfaFactorRequired,
        "an enrolled second factor is required",
    )
}

fn limited_error(retry_after: std::time::Duration) -> AsterError {
    let seconds = retry_after.as_secs().max(1);
    AsterError::rate_limited(format!("too many attempts; retry in {seconds} seconds"))
        .with_retry_after(seconds)
}

fn factor_info(user_id: i64, enabled_at: DateTime<Utc>) -> MfaFactorInfo {
    MfaFactorInfo {
        id: user_id,
        method: MfaPersistentFactorMethod::Totp,
        name: "Authenticator app".to_string(),
        enabled_at,
        last_used_at: None,
    }
}

/// Summarizes an account's MFA enrollment.
pub async fn get_status(state: &impl SharedRuntimeState, user_id: i64) -> Result<MfaStatus> {
    let status = state
        .account_kernel()
        .mfa()
        .status(aster_forge_auth::AccountId::new(user_id))
        .await
        .map_err(mfa_error)?;
    let factors = status
        .totp_enabled_at
        .map(|enabled_at| vec![factor_info(user_id, enabled_at)])
        .unwrap_or_default();
    Ok(MfaStatus {
        enabled: !factors.is_empty(),
        factors,
        recovery_codes_remaining: status.recovery_codes_remaining,
    })
}

async fn load_account_status<S: SharedRuntimeState>(
    state: &S,
    user_id: i64,
) -> Result<aster_forge_auth::accounts::Account> {
    state
        .account_kernel()
        .accounts()
        .find_in(
            state.writer_db(),
            aster_forge_auth::AccountId::new(user_id),
        )
        .await
        .map_err(account_error)?
        .ok_or_else(|| AsterError::record_not_found(format!("user #{user_id}")))
}

fn ensure_can_manage(account: &aster_forge_auth::accounts::Account) -> Result<()> {
    if account.status() != aster_forge_auth::accounts::AccountStatus::Active {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    match account.standing() {
        aster_forge_auth::accounts::EmailStanding::AwaitingActivation => {
            Err(AsterError::auth_pending_activation(
                "account pending activation",
            ))
        }
        _ => Ok(()),
    }
}

async fn current_proof<S: SharedRuntimeState>(
    state: &S,
    req: &HttpRequest,
) -> Result<SessionProof> {
    let live = local::current_live(state, req).await?;
    SessionProof::new(&live).map_err(|_| {
        auth_forbidden_with_code(
            ApiErrorCode::AuthPasswordChangeRequired,
            "a restricted session cannot manage MFA",
        )
    })
}

/// Starts TOTP enrollment under the signed-in session, returning the staged secret once.
pub async fn start_totp_setup_for_request(
    state: &impl SharedRuntimeState,
    req: &HttpRequest,
    _audit_ctx: &AuditContext,
) -> Result<TotpSetupStartResponse> {
    let proof = current_proof(state, req).await?;
    let kernel = state.account_kernel();
    let issuer = branding::title_or_default(state.runtime_config());
    let staged = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<(String, String, DateTime<Utc>)> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            ensure_can_manage(held.held().account())?;
            let user_id = held.held().account().id().get();
            let status = kernel
                .mfa()
                .status(held.held().account().id())
                .await
                .map_err(mfa_error)?;
            if status.totp_enabled_at.is_some() {
                return Err(auth_forbidden_with_code(
                    ApiErrorCode::AuthMfaFactorAlreadyExists,
                    "TOTP MFA is already enabled",
                ));
            }
            let label = held.held().account().email().to_owned();
            let enrollment = kernel
                .mfa()
                .stage_totp_in(held.into_held(), &issuer, &label)
                .await
                .map_err(mfa_error)?;
            Ok((
                user_id.to_string(),
                enrollment.secret_base32().to_owned(),
                enrollment.expires_at(),
            ))
        },
    )
    .await?;
    // Re-stage is not needed; build the URI from the secret/issuer/label directly using the
    // same RFC 6238 parameters Forge uses.
    let user_id = proof.account().get();
    let account = load_account_status(state, user_id).await?;
    let label = account.email();
    let (_, secret, _expires_at) = staged;
    Ok(TotpSetupStartResponse {
        flow_token: "staged".to_string(),
        expires_in: TOTP_ENROLLMENT_TTL.as_secs(),
        otpauth_uri: totp::otpauth_uri(&secret, &issuer, label),
        secret,
    })
}

/// Completes TOTP enrollment by confirming a staged secret and returning fresh recovery codes.
pub async fn verify_totp_setup_for_request(
    state: &impl SharedRuntimeState,
    req: &HttpRequest,
    input: TotpSetupFinishRequest,
    audit_ctx: &AuditContext,
) -> Result<TotpSetupFinishResponse> {
    let proof = current_proof(state, req).await?;
    let kernel = state.account_kernel();
    enum SetupOutcome {
        Confirmed(Vec<String>),
        Rejected,
        Limited(std::time::Duration),
        SignInAgain,
    }
    let outcome = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<SetupOutcome> {
            let SessionLock::Held(held) = kernel
                .accounts()
                .lock_session(auth, &proof, Recency::Any)
                .await
                .map_err(account_error)?
            else {
                return Ok(SetupOutcome::SignInAgain);
            };
            ensure_can_manage(held.held().account())?;
            let (held_mfa, outcome) = kernel
                .mfa()
                .confirm_totp_in(
                    held.into_held(),
                    kernel.mfa_sensitive_budget(),
                    input.code.trim(),
                )
                .await
                .map_err(mfa_error)?;
            match outcome {
                SecondFactorOutcome::Accepted => {
                    let codes = kernel
                        .mfa()
                        .replace_recovery_codes_in(held_mfa, DEFAULT_RECOVERY_CODES)
                        .await
                        .map_err(mfa_error)?;
                    Ok(SetupOutcome::Confirmed(
                        codes.codes().into_iter().map(str::to_owned).collect(),
                    ))
                }
                SecondFactorOutcome::Rejected => Ok(SetupOutcome::Rejected),
                SecondFactorOutcome::Limited { retry_after } => {
                    Ok(SetupOutcome::Limited(retry_after))
                }
            }
        },
    )
    .await?;
    match outcome {
        SetupOutcome::Confirmed(recovery_codes) => {
            let user_id = proof.account().get();
            let status = kernel.mfa().status(proof.account()).await.map_err(mfa_error)?;
            let factor = factor_info(
                user_id,
                status.totp_enabled_at.unwrap_or_else(Utc::now),
            );
            audit::log(
                state,
                audit_ctx,
                audit::AuditAction::UserMfaEnable,
                audit::AuditEntityType::MfaFactor,
                Some(factor.id),
                Some(&factor.name),
                audit::details(audit::UserMfaManageAuditDetails {
                    method: factor.method,
                    factor_id: Some(factor.id),
                    factor_name: Some(&factor.name),
                    factor_count: None,
                    recovery_code_count: Some(recovery_codes.len()),
                }),
            )
            .await;
            Ok(TotpSetupFinishResponse {
                factor,
                recovery_codes,
            })
        }
        SetupOutcome::Rejected => Err(invalid_code()),
        SetupOutcome::Limited(retry_after) => Err(limited_error(retry_after)),
        SetupOutcome::SignInAgain => Err(AsterError::auth_token_invalid("the session ended")),
    }
}

/// Legacy service-level TOTP setup (no request proof): opens an account-level lock and stages a
/// secret. HTTP routes use [`start_totp_setup_for_request`].
pub async fn start_totp_setup(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<TotpSetupStartResponse> {
    let kernel = state.account_kernel();
    let issuer = branding::title_or_default(state.runtime_config());
    let user_id_copy = user_id;
    let (secret, label) = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<(String, String)> {
            let AccountLock::Held(held) = kernel
                .accounts()
                .lock(auth, aster_forge_auth::AccountId::new(user_id_copy))
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id_copy}")));
            };
            ensure_can_manage(held.account())?;
            let label = held.account().email().to_owned();
            let enrollment = kernel
                .mfa()
                .stage_totp_in(held, &issuer, &label)
                .await
                .map_err(mfa_error)?;
            Ok((enrollment.secret_base32().to_owned(), label))
        },
    )
    .await?;
    Ok(TotpSetupStartResponse {
        flow_token: "staged".to_string(),
        expires_in: TOTP_ENROLLMENT_TTL.as_secs(),
        otpauth_uri: totp::otpauth_uri(&secret, &issuer, &label),
        secret,
    })
}

/// Completes TOTP enrollment for an explicit user id (legacy service-level helper).
pub async fn verify_totp_setup(
    state: &impl SharedRuntimeState,
    user_id: i64,
    input: TotpSetupFinishRequest,
    audit_ctx: &AuditContext,
) -> Result<TotpSetupFinishResponse> {
    let kernel = state.account_kernel();
    enum Outcome {
        Confirmed(Vec<String>),
        Rejected,
        Limited(std::time::Duration),
    }
    let outcome = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Outcome> {
            let AccountLock::Held(held) = kernel
                .accounts()
                .lock(auth, aster_forge_auth::AccountId::new(user_id))
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            ensure_can_manage(held.account())?;
            let (held_mfa, outcome) = kernel
                .mfa()
                .confirm_totp_in(
                    held,
                    kernel.mfa_sensitive_budget(),
                    input.code.trim(),
                )
                .await
                .map_err(mfa_error)?;
            match outcome {
                SecondFactorOutcome::Accepted => {
                    let codes = kernel
                        .mfa()
                        .replace_recovery_codes_in(held_mfa, DEFAULT_RECOVERY_CODES)
                        .await
                        .map_err(mfa_error)?;
                    Ok(Outcome::Confirmed(
                        codes.codes().into_iter().map(str::to_owned).collect(),
                    ))
                }
                SecondFactorOutcome::Rejected => Ok(Outcome::Rejected),
                SecondFactorOutcome::Limited { retry_after } => {
                    Ok(Outcome::Limited(retry_after))
                }
            }
        },
    )
    .await?;
    match outcome {
        Outcome::Confirmed(recovery_codes) => {
            let status = kernel
                .mfa()
                .status(aster_forge_auth::AccountId::new(user_id))
                .await
                .map_err(mfa_error)?;
            let factor = factor_info(
                user_id,
                status.totp_enabled_at.unwrap_or_else(Utc::now),
            );
            audit::log(
                state,
                audit_ctx,
                audit::AuditAction::UserMfaEnable,
                audit::AuditEntityType::MfaFactor,
                Some(factor.id),
                Some(&factor.name),
                audit::details(audit::UserMfaManageAuditDetails {
                    method: factor.method,
                    factor_id: Some(factor.id),
                    factor_name: Some(&factor.name),
                    factor_count: None,
                    recovery_code_count: Some(recovery_codes.len()),
                }),
            )
            .await;
            Ok(TotpSetupFinishResponse {
                factor,
                recovery_codes,
            })
        }
        Outcome::Rejected => Err(invalid_code()),
        Outcome::Limited(retry_after) => Err(limited_error(retry_after)),
    }
}

/// Removes the account's TOTP factor and every recovery code after sensitive verification.
pub async fn delete_factor_for_request(
    state: &impl SharedRuntimeState,
    req: &HttpRequest,
    factor_id: i64,
    input: MfaSensitiveActionRequest,
    audit_ctx: &AuditContext,
) -> Result<bool> {
    let proof = current_proof(state, req).await?;
    let Some(code) = input
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(invalid_code());
    };
    let audit_info = local::audit_info_from_context(audit_ctx);
    let kernel = state.account_kernel();
    let account_id = proof.account();
    let removed = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<bool> {
            let ReverifyLock::Pending(pending) = kernel
                .accounts()
                .reverify(auth, &proof)
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            let email_codes = kernel
                .flows()
                .email_codes_in(&pending, &audit_info)
                .await
                .map_err(map_flow_error)?;
            match kernel
                .mfa()
                .second_factor_in(
                    pending,
                    ReverifyInput::Totp(code),
                    kernel.mfa_sensitive_budget(),
                    &email_codes,
                )
                .await
                .map_err(mfa_error)?
            {
                SignInDecision::Completed(reverified) => {
                    if factor_id != account_id.get() {
                        return Err(AsterError::record_not_found(format!(
                            "MFA factor #{factor_id}"
                        )));
                    }
                    let status = kernel.mfa().status(account_id).await.map_err(mfa_error)?;
                    if status.totp_enabled_at.is_none() {
                        return Err(AsterError::record_not_found(format!(
                            "MFA factor #{factor_id}"
                        )));
                    }
                    let held = reverified.into_held();
                    kernel
                        .mfa()
                        .delete_account_in(held.auth())
                        .await
                        .map_err(mfa_error)?;
                    Ok(true)
                }
                SignInDecision::Rejected => Err(invalid_code()),
                SignInDecision::Limited { retry_after } => Err(limited_error(retry_after)),
                SignInDecision::SignInAgain(()) => {
                    Err(AsterError::auth_token_invalid("the session ended"))
                }
                SignInDecision::SecondFactorNeeded(()) => Err(factor_required()),
            }
        },
    )
    .await?;
    if removed {
        audit::log(
            state,
            audit_ctx,
            audit::AuditAction::UserMfaDisable,
            audit::AuditEntityType::MfaFactor,
            Some(factor_id),
            Some("Authenticator app"),
            audit::details(audit::UserMfaManageAuditDetails {
                method: MfaPersistentFactorMethod::Totp,
                factor_id: Some(factor_id),
                factor_name: Some("Authenticator app"),
                factor_count: None,
                recovery_code_count: None,
            }),
        )
        .await;
    }
    Ok(removed)
}

/// Legacy service helper for direct tests: sensitive MFA operations require a request proof.
pub async fn delete_factor(
    _state: &impl SharedRuntimeState,
    _user_id: i64,
    _factor_id: i64,
    _input: MfaSensitiveActionRequest,
    _audit_ctx: &AuditContext,
) -> Result<bool> {
    Err(factor_required())
}

/// Regenerates the account's recovery codes after sensitive TOTP verification.
pub async fn regenerate_recovery_codes_for_request(
    state: &impl SharedRuntimeState,
    req: &HttpRequest,
    input: MfaSensitiveActionRequest,
    audit_ctx: &AuditContext,
) -> Result<Vec<String>> {
    let proof = current_proof(state, req).await?;
    let Some(code) = input
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(invalid_code());
    };
    let audit_info = local::audit_info_from_context(audit_ctx);
    let kernel = state.account_kernel();
    let account_id = proof.account();
    let codes = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<Vec<String>> {
            let ReverifyLock::Pending(pending) = kernel
                .accounts()
                .reverify(auth, &proof)
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::auth_token_invalid("the session ended"));
            };
            let email_codes = kernel
                .flows()
                .email_codes_in(&pending, &audit_info)
                .await
                .map_err(map_flow_error)?;
            match kernel
                .mfa()
                .second_factor_in(
                    pending,
                    ReverifyInput::Totp(code),
                    kernel.mfa_sensitive_budget(),
                    &email_codes,
                )
                .await
                .map_err(mfa_error)?
            {
                SignInDecision::Completed(reverified) => {
                    let status = kernel.mfa().status(account_id).await.map_err(mfa_error)?;
                    if status.totp_enabled_at.is_none() {
                        return Err(factor_required());
                    }
                    let held = reverified.into_held();
                    let codes = kernel
                        .mfa()
                        .replace_recovery_codes_in(held, DEFAULT_RECOVERY_CODES)
                        .await
                        .map_err(mfa_error)?;
                    Ok(codes.codes().into_iter().map(str::to_owned).collect())
                }
                SignInDecision::Rejected => Err(invalid_code()),
                SignInDecision::Limited { retry_after } => Err(limited_error(retry_after)),
                SignInDecision::SignInAgain(()) => {
                    Err(AsterError::auth_token_invalid("the session ended"))
                }
                SignInDecision::SecondFactorNeeded(()) => Err(factor_required()),
            }
        },
    )
    .await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::UserMfaRecoveryCodesRegenerate,
        audit::AuditEntityType::MfaFactor,
        None,
        None,
        audit::details(audit::UserMfaManageAuditDetails {
            method: MfaPersistentFactorMethod::Totp,
            factor_id: None,
            factor_name: None,
            factor_count: None,
            recovery_code_count: Some(codes.len()),
        }),
    )
    .await;
    Ok(codes)
}

/// Legacy regenerate helper for direct service tests: TOTP confirmation is required.
pub async fn regenerate_recovery_codes(
    state: &impl SharedRuntimeState,
    _user_id: i64,
    _input: MfaSensitiveActionRequest,
    _audit_ctx: &AuditContext,
) -> Result<Vec<String>> {
    let _ = state;
    Err(factor_required())
}

/// Administrator emergency MFA reset: removes every Forge second factor and ends every session.
pub async fn reset_user_mfa(
    state: &impl SharedRuntimeState,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let kernel = state.account_kernel();
    let (username, factor_count, recovery_code_count) = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<(String, usize, usize)> {
            let AccountLock::Held(mut held) = kernel
                .accounts()
                .lock(auth, aster_forge_auth::AccountId::new(user_id))
                .await
                .map_err(account_error)?
            else {
                return Err(AsterError::record_not_found(format!("user #{user_id}")));
            };
            let username = held.account().username().to_owned();
            let status = kernel
                .mfa()
                .status(held.account().id())
                .await
                .map_err(mfa_error)?;
            let factor_count = usize::from(status.totp_enabled_at.is_some());
            let recovery_code_count = usize::try_from(status.recovery_codes_remaining).unwrap_or(usize::MAX);
            kernel
                .accounts()
                .bump_session_version(&mut held)
                .await
                .map_err(account_error)?;
            let held_mfa = held.advance::<aster_forge_auth::stage::Mfa>();
            kernel
                .mfa()
                .delete_account_in(held_mfa.auth())
                .await
                .map_err(mfa_error)?;
            Ok((username, factor_count, recovery_code_count))
        },
    )
    .await?;
    if let Some(mut profile) = account_profile_repo::find_by_id(state.writer_db(), user_id).await? {
        profile.updated_at = Utc::now();
        account_profile_repo::update(state.writer_db(), profile.into_active_model()).await?;
    }
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::AdminResetUserMfa,
        audit::AuditEntityType::MfaFactor,
        None,
        Some(&username),
        audit::details(audit::UserMfaManageAuditDetails {
            method: MfaPersistentFactorMethod::Totp,
            factor_id: None,
            factor_name: None,
            factor_count: Some(factor_count),
            recovery_code_count: Some(recovery_code_count),
        }),
    )
    .await;
    Ok(())
}

/// Verifies a pending-sign-in MFA challenge from the request's pending-sign-in cookie.
pub async fn verify_pending_challenge(
    state: &impl SharedRuntimeState,
    req: &HttpRequest,
    method: MfaMethod,
    code: &str,
    delivery: SessionDelivery,
    audit_info: &audit::AuditRequestInfo,
) -> Result<MfaVerifyOutcome> {
    verify_pending_second_factor(state, req, method, code, delivery, audit_info).await
}

/// Legacy service helper retained for tests and old callers: a pending sign-in requires its
/// browser cookie, so a bare flow token cannot complete one.
pub async fn verify_challenge(
    _state: &impl SharedRuntimeState,
    _flow_token: &str,
    _method: MfaMethod,
    _code: &str,
    _audit_info: &audit::AuditRequestInfo,
    _browser_proof: Option<&str>,
) -> Result<local::LoginResult> {
    Err(auth_mfa_failed_with_code(
        ApiErrorCode::AuthMfaFlowInvalid,
        "MFA challenge is invalid",
    ))
}

/// Legacy service helper retained for tests: sending a login email code requires the pending
/// sign-in cookie.
pub async fn send_email_code(
    _state: &impl SharedRuntimeState,
    _flow_token: &str,
    _audit_info: &audit::AuditRequestInfo,
    _browser_proof: Option<&str>,
) -> Result<MfaEmailCodeSendResponse> {
    Err(auth_mfa_failed_with_code(
        ApiErrorCode::AuthMfaFlowInvalid,
        "MFA challenge is invalid",
    ))
}

/// Sends a login email code for the pending sign-in the request's cookie names.
pub async fn send_pending_email_code(
    state: &impl MailRuntimeState,
    req: &HttpRequest,
    audit_info: &audit::AuditRequestInfo,
) -> Result<local::EmailCodeOutcome> {
    local::send_pending_email_code(state, req, audit_info).await
}

