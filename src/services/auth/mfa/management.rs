//! MFA 自助管理与管理员重置。

use aster_forge_db::transaction;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};
use serde::{Deserialize, Serialize};

use crate::api::api_error_code::ApiErrorCode;
use crate::config::branding;
use crate::db::repository::{
    mfa_attempt_budget_repo, mfa_email_code_repo, mfa_factor_repo, mfa_login_flow_repo,
    mfa_recovery_code_repo, mfa_totp_setup_flow_repo, mfa_totp_used_step_repo, user_repo,
};
use crate::errors::{AsterError, Result, auth_forbidden_with_code, auth_mfa_failed_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::{auth::local, ops::audit};
use aster_drive_model::entities::{mfa_factor, mfa_totp_setup_flow};
use aster_drive_model::types::MfaPersistentFactorMethod;
use aster_forge_utils::numbers::u64_to_i64;

use super::{
    MFA_SETUP_FLOW_TTL_SECS, budget, crypto, now_utc, persistent_factor_method_label,
    recovery_codes, totp,
};

/// MFA enrollment summary served to the self-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaStatus {
    /// Whether any persistent MFA factor is enrolled for the account.
    pub enabled: bool,
    /// Enrolled persistent factors; challenge-only methods (recovery codes, email codes) are
    /// never listed here.
    pub factors: Vec<MfaFactorInfo>,
    /// Unused recovery codes left on the account.
    pub recovery_codes_remaining: u64,
}

/// One enrolled persistent MFA factor, as surfaced by the self-management UI.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct MfaFactorInfo {
    /// Factor row primary key.
    pub id: i64,
    /// 只返回长期持久化 factor。恢复码和邮箱验证码不会出现在 MFA factor 列表里。
    pub method: MfaPersistentFactorMethod,
    /// Display name assigned at enrollment time.
    pub name: String,
    /// When the factor became active.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub enabled_at: chrono::DateTime<Utc>,
    /// Last successful verification; `None` until first use.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub last_used_at: Option<chrono::DateTime<Utc>>,
}

/// Response of starting TOTP enrollment: a pending setup flow plus enrollment material.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct TotpSetupStartResponse {
    /// Opaque single-use setup-flow token; presented again to finish enrollment.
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
    /// Setup-flow token returned by the start call.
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
    /// Second-factor confirmation: a TOTP code or a recovery code; `None` always fails.
    pub code: Option<String>,
}

struct PreparedTotpSetup {
    flow: mfa_totp_setup_flow::Model,
    secret: Vec<u8>,
    factor_name: String,
}

enum PreparedSensitiveMfaCode {
    Invalid,
    Totp { code: String },
    Recovery(recovery_codes::VerifiedRecoveryCode),
}

/// Summarizes an account's MFA enrollment: persistent factors and remaining recovery codes.
pub async fn get_status(state: &impl SharedRuntimeState, user_id: i64) -> Result<MfaStatus> {
    let factors = mfa_factor_repo::list_for_user(state.writer_db(), user_id)
        .await?
        .into_iter()
        .map(factor_info)
        .collect::<Vec<_>>();
    let recovery_codes_remaining =
        mfa_recovery_code_repo::count_unused_for_user(state.writer_db(), user_id).await?;
    Ok(MfaStatus {
        enabled: !factors.is_empty(),
        factors,
        recovery_codes_remaining,
    })
}

/// Starts TOTP enrollment: generates a secret, persists it encrypted inside a single-use setup
/// flow, and returns the base32 secret plus `otpauth://` URI for the authenticator app.
///
/// Nothing is enabled yet; enrollment completes only through [`verify_totp_setup`].
///
/// # Errors
/// Returns forbidden for disabled accounts and `AuthMfaFactorAlreadyExists` when a TOTP factor
/// is already enrolled.
pub async fn start_totp_setup(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<TotpSetupStartResponse> {
    let user = user_repo::find_by_id(state.writer_db(), user_id).await?;
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if mfa_factor_repo::find_totp_for_user(state.writer_db(), user_id)
        .await?
        .is_some()
    {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthMfaFactorAlreadyExists,
            "TOTP MFA is already enabled",
        ));
    }

    let secret = totp::generate_secret();
    let secret_base32 = totp::encode_secret(&secret);
    let flow_token = format!("mfs_{}", aster_forge_utils::id::new_short_token());
    let aad = crypto::setup_flow_aad(user_id);
    let encrypted = crypto::encrypt_secret(
        state
            .config()
            .auth
            .envelope_key(crate::config::MasterKeySetting::Master),
        aad.as_bytes(),
        &secret,
    )?;
    let now = now_utc();
    let ttl = u64_to_i64(MFA_SETUP_FLOW_TTL_SECS, "mfa setup flow ttl")?;
    mfa_totp_setup_flow_repo::create(
        state.writer_db(),
        mfa_totp_setup_flow::ActiveModel {
            flow_token_hash: Set(crypto::token_hash(&flow_token)),
            user_id: Set(user_id),
            secret_ciphertext: Set(encrypted),
            secret_version: Set(1),
            expires_at: Set(now + Duration::seconds(ttl)),
            consumed_at: Set(None),
            created_at: Set(now),
            ..Default::default()
        },
    )
    .await?;

    let issuer = branding::title_or_default(state.runtime_config());
    let account = if user.email.is_empty() {
        user.username.as_str()
    } else {
        user.email.as_str()
    };
    Ok(TotpSetupStartResponse {
        flow_token,
        expires_in: MFA_SETUP_FLOW_TTL_SECS,
        otpauth_uri: totp::otpauth_uri(&secret_base32, &issuer, account),
        secret: secret_base32,
    })
}

/// Completes TOTP enrollment by verifying a live code against the setup flow's secret.
///
/// Validation runs twice: once outside the transaction (cheap rejection) and again under locks
/// together with the single-use consumption of the flow. The factor insert, secret
/// re-encryption, and recovery-code replacement commit atomically; the codes are returned once
/// and never stored in plaintext.
///
/// # Errors
/// Returns invalid-flow, factor-already-exists, invalid-code, or persistence errors.
pub async fn verify_totp_setup(
    state: &impl SharedRuntimeState,
    user_id: i64,
    input: TotpSetupFinishRequest,
    audit_ctx: &audit::AuditContext,
) -> Result<TotpSetupFinishResponse> {
    let flow_token_hash = crypto::token_hash(input.flow_token.trim());
    validate_totp_setup(
        state.writer_db(),
        state,
        user_id,
        &flow_token_hash,
        &input,
        now_utc(),
    )
    .await?;
    let generated_recovery_codes = recovery_codes::generate_for_user(state, user_id).await?;

    let now = now_utc();
    let txn = transaction::begin_write(state.writer_db()).await?;
    let result = async {
        let prepared =
            validate_totp_setup(&txn, state, user_id, &flow_token_hash, &input, now).await?;
        if !mfa_totp_setup_flow_repo::consume(&txn, prepared.flow.id, now).await? {
            return Err(AsterError::auth_token_invalid(
                "TOTP setup flow has already been consumed",
            ));
        }

        let factor_aad = crypto::factor_aad(user_id, MfaPersistentFactorMethod::Totp.as_str());
        let encrypted_secret = crypto::encrypt_secret(
            state
                .config()
                .auth
                .envelope_key(crate::config::MasterKeySetting::Master),
            factor_aad.as_bytes(),
            &prepared.secret,
        )?;
        let factor = mfa_factor_repo::create(
            &txn,
            mfa_factor::ActiveModel {
                user_id: Set(user_id),
                method: Set(MfaPersistentFactorMethod::Totp),
                name: Set(prepared.factor_name),
                secret_ciphertext: Set(encrypted_secret),
                secret_version: Set(1),
                enabled_at: Set(now),
                last_used_at: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await?;
        let recovery_codes =
            recovery_codes::replace_for_user(&txn, user_id, generated_recovery_codes).await?;
        Ok::<_, AsterError>((factor_info(factor), recovery_codes))
    }
    .await;

    match result {
        Ok((factor, recovery_codes)) => {
            transaction::commit(txn).await?;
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
        Err(error) => {
            transaction::rollback(txn).await?;
            Err(error)
        }
    }
}

/// Removes one persistent MFA factor and every dependent MFA record (recovery codes, email
/// codes, login flows, setup flows, used TOTP steps).
///
/// Requires a verified second-factor confirmation and consumes one sensitive-action budget
/// slot. Rejected confirmations still commit their attempt-budget increment; other failures
/// roll back.
///
/// # Errors
/// Returns not-found, invalid-code, attempts-exceeded, or persistence errors. `Ok(false)`
/// means the factor was already gone.
pub async fn delete_factor(
    state: &impl SharedRuntimeState,
    user_id: i64,
    factor_id: i64,
    input: MfaSensitiveActionRequest,
    audit_ctx: &audit::AuditContext,
) -> Result<bool> {
    budget::ensure_available(
        state.writer_db(),
        user_id,
        budget::Purpose::Sensitive,
        now_utc(),
    )
    .await?;
    let prepared_code =
        prepare_sensitive_mfa_code(state.writer_db(), state, user_id, input.code.as_deref())
            .await?;
    let txn = transaction::begin_write(state.writer_db()).await?;
    let result = async {
        let user = mfa_attempt_budget_repo::lock_account(&txn, user_id).await?;
        ensure_user_can_manage_mfa(&user)?;
        verify_prepared_sensitive_mfa_code(&txn, state, user_id, &prepared_code).await?;
        let factor = mfa_factor_repo::find_by_id_for_user(&txn, factor_id, user_id)
            .await?
            .ok_or_else(|| AsterError::record_not_found(format!("MFA factor #{factor_id}")))?;
        mfa_recovery_code_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_email_code_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_login_flow_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_totp_setup_flow_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_totp_used_step_repo::delete_all_for_factor(&txn, factor_id).await?;
        let deleted = mfa_factor_repo::delete_for_user(&txn, factor_id, user_id).await?;
        Ok::<_, AsterError>((deleted, factor_info(factor)))
    }
    .await;
    match result {
        Ok((deleted, factor)) => {
            transaction::commit(txn).await?;
            if deleted {
                audit::log_with_details(
                    state,
                    audit_ctx,
                    audit::AuditAction::UserMfaDisable,
                    audit::AuditEntityType::MfaFactor,
                    Some(factor_id),
                    Some(&factor.name),
                    || {
                        audit::details(audit::UserMfaManageAuditDetails {
                            method: factor.method,
                            factor_id: Some(factor.id),
                            factor_name: Some(&factor.name),
                            factor_count: None,
                            recovery_code_count: None,
                        })
                    },
                )
                .await;
            }
            Ok(deleted)
        }
        Err(error) => {
            match error.api_error_code_override() {
                Some(ApiErrorCode::AuthMfaCodeInvalid | ApiErrorCode::AuthMfaAttemptsExceeded) => {
                    transaction::commit(txn).await?
                }
                _ => transaction::rollback(txn).await?,
            }
            Err(error)
        }
    }
}

/// Replaces the account's recovery codes with a fresh set after a verified second-factor
/// confirmation.
///
/// Old codes stop working immediately; the new codes are returned once and stored only as
/// hashes. Rejected confirmations still commit their attempt-budget increment; other failures
/// roll back without touching existing codes.
///
/// # Errors
/// Returns invalid-code, attempts-exceeded, or persistence errors.
pub async fn regenerate_recovery_codes(
    state: &impl SharedRuntimeState,
    user_id: i64,
    input: MfaSensitiveActionRequest,
    audit_ctx: &audit::AuditContext,
) -> Result<Vec<String>> {
    budget::ensure_available(
        state.writer_db(),
        user_id,
        budget::Purpose::Sensitive,
        now_utc(),
    )
    .await?;
    let prepared_code =
        prepare_sensitive_mfa_code(state.writer_db(), state, user_id, input.code.as_deref())
            .await?;
    let generated_recovery_codes = match &prepared_code {
        PreparedSensitiveMfaCode::Invalid => None,
        _ => Some(recovery_codes::generate_for_user(state, user_id).await?),
    };
    let txn = transaction::begin_write(state.writer_db()).await?;
    let result = async {
        let user = mfa_attempt_budget_repo::lock_account(&txn, user_id).await?;
        ensure_user_can_manage_mfa(&user)?;
        verify_prepared_sensitive_mfa_code(&txn, state, user_id, &prepared_code).await?;
        recovery_codes::replace_for_user(
            &txn,
            user_id,
            generated_recovery_codes.ok_or_else(|| {
                AsterError::internal_error(
                    "verified MFA confirmation has no generated recovery codes",
                )
            })?,
        )
        .await
    }
    .await;
    match result {
        Ok(codes) => {
            transaction::commit(txn).await?;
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
        Err(error) => {
            match error.api_error_code_override() {
                Some(ApiErrorCode::AuthMfaCodeInvalid | ApiErrorCode::AuthMfaAttemptsExceeded) => {
                    transaction::commit(txn).await?
                }
                _ => transaction::rollback(txn).await?,
            }
            Err(error)
        }
    }
}

/// Administrator emergency reset: drops every MFA record of the account, bumps its session
/// version, and revokes all sessions so the account can enroll MFA again.
///
/// Counts of the destroyed factors, recovery codes, and used steps are written to the audit
/// entry inside the same transaction, then reported after commit.
///
/// # Errors
/// Returns persistence errors only; the whole reset rolls back on failure.
pub async fn reset_user_mfa(
    state: &impl SharedRuntimeState,
    user_id: i64,
    audit_ctx: &audit::AuditContext,
) -> Result<()> {
    let txn = transaction::begin_write(state.writer_db()).await?;
    let result = async {
        let user = mfa_attempt_budget_repo::lock_account(&txn, user_id).await?;
        user_repo::bump_session_version(&txn, user_id).await?;
        let factors = mfa_factor_repo::list_for_user(&txn, user_id).await?;
        let factor_count = factors.len();
        let recovery_code_count = mfa_recovery_code_repo::list_unused_for_user(&txn, user_id)
            .await?
            .len();
        mfa_totp_used_step_repo::delete_all_for_factors(
            &txn,
            factors.iter().map(|factor| factor.id).collect(),
        )
        .await?;
        mfa_attempt_budget_repo::delete_for_user(&txn, user_id).await?;
        mfa_factor_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_recovery_code_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_email_code_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_login_flow_repo::delete_all_for_user(&txn, user_id).await?;
        mfa_totp_setup_flow_repo::delete_all_for_user(&txn, user_id).await?;
        crate::db::repository::auth_session_repo::delete_all_for_user(&txn, user_id).await?;
        let username = user.username.clone();
        let mut active = user.into_active_model();
        active.updated_at = Set(now_utc());
        active.update(&txn).await.map_err(AsterError::from)?;
        Ok::<_, AsterError>((username, factor_count, recovery_code_count))
    }
    .await;
    match result {
        Ok((username, factor_count, recovery_code_count)) => {
            transaction::commit(txn).await?;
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
        Err(error) => {
            transaction::rollback(txn).await?;
            Err(error)
        }
    }
}

async fn validate_totp_setup<C: sea_orm::ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user_id: i64,
    flow_token_hash: &str,
    input: &TotpSetupFinishRequest,
    now: chrono::DateTime<Utc>,
) -> Result<PreparedTotpSetup> {
    let user = user_repo::find_by_id(db, user_id).await?;
    ensure_user_can_manage_mfa(&user)?;
    if mfa_factor_repo::find_totp_for_user(db, user_id)
        .await?
        .is_some()
    {
        return Err(auth_forbidden_with_code(
            ApiErrorCode::AuthMfaFactorAlreadyExists,
            "TOTP MFA is already enabled",
        ));
    }
    let flow = mfa_totp_setup_flow_repo::find_active_by_flow_token_hash(db, flow_token_hash, now)
        .await?
        .ok_or_else(|| AsterError::auth_token_invalid("TOTP setup flow is invalid"))?;
    if flow.user_id != user_id {
        return Err(AsterError::auth_forbidden(
            "TOTP setup flow does not belong to user",
        ));
    }
    let aad = crypto::setup_flow_aad(user_id);
    let secret = crypto::decrypt_secret(
        state
            .config()
            .auth
            .envelope_key(crate::config::MasterKeySetting::Master),
        aad.as_bytes(),
        &flow.secret_ciphertext,
    )?;
    if !totp::verify_code(&secret, &input.code, now)? {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaCodeInvalid,
            "invalid TOTP code",
        ));
    }
    let factor_name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Authenticator app")
        .to_string();
    Ok(PreparedTotpSetup {
        flow,
        secret,
        factor_name,
    })
}

async fn prepare_sensitive_mfa_code<C: sea_orm::ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user_id: i64,
    code: Option<&str>,
) -> Result<PreparedSensitiveMfaCode> {
    let user = user_repo::find_by_id(db, user_id).await?;
    ensure_user_can_manage_mfa(&user)?;
    let Some(code) = code.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(PreparedSensitiveMfaCode::Invalid);
    };
    if looks_like_totp_code(code)
        && let Some(factor) = mfa_factor_repo::find_totp_for_user(db, user_id).await?
    {
        let aad = crypto::factor_aad(user_id, persistent_factor_method_label(factor.method));
        let secret = crypto::decrypt_secret(
            state
                .config()
                .auth
                .envelope_key(crate::config::MasterKeySetting::Master),
            aad.as_bytes(),
            &factor.secret_ciphertext,
        )?;
        if totp::verify_code(&secret, code, now_utc())? {
            return Ok(PreparedSensitiveMfaCode::Totp {
                code: code.to_string(),
            });
        }
    }
    if looks_like_recovery_code(code)
        && let Some(verified) = recovery_codes::verify(state, db, user_id, code).await?
    {
        return Ok(PreparedSensitiveMfaCode::Recovery(verified));
    }
    Ok(PreparedSensitiveMfaCode::Invalid)
}

async fn verify_prepared_sensitive_mfa_code<C: sea_orm::ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user_id: i64,
    prepared: &PreparedSensitiveMfaCode,
) -> Result<()> {
    let now = now_utc();
    budget::ensure_available(db, user_id, budget::Purpose::Sensitive, now).await?;
    let verified = match prepared {
        PreparedSensitiveMfaCode::Invalid => false,
        PreparedSensitiveMfaCode::Totp { code } => {
            if let Some(factor) = mfa_factor_repo::find_totp_for_user(db, user_id).await? {
                let aad =
                    crypto::factor_aad(user_id, persistent_factor_method_label(factor.method));
                let secret = crypto::decrypt_secret(
                    state
                        .config()
                        .auth
                        .envelope_key(crate::config::MasterKeySetting::Master),
                    aad.as_bytes(),
                    &factor.secret_ciphertext,
                )?;
                let now = now_utc();
                match totp::verify_code_matching_step(&secret, code, now)? {
                    Some(step) => {
                        let step = aster_forge_utils::numbers::u64_to_i64(step, "totp time step")?;
                        // 同一验证码只能消费一个敏感操作；重放按无效码拒绝。
                        if !mfa_totp_used_step_repo::record_used_step(db, factor.id, step, now)
                            .await?
                        {
                            false
                        } else {
                            mfa_totp_used_step_repo::delete_steps_before(
                                db,
                                factor.id,
                                totp::replay_guard_min_step(now),
                            )
                            .await?;
                            true
                        }
                    }
                    None => false,
                }
            } else {
                false
            }
        }
        PreparedSensitiveMfaCode::Recovery(verified) => {
            recovery_codes::consume_verified(db, user_id, verified).await?
        }
    };
    if verified {
        budget::reset(db, user_id, budget::Purpose::Sensitive, now).await?;
        Ok(())
    } else {
        let blocked = budget::record_failure(db, user_id, budget::Purpose::Sensitive, now).await?;
        Err(auth_mfa_failed_with_code(
            match blocked {
                true => ApiErrorCode::AuthMfaAttemptsExceeded,
                false => ApiErrorCode::AuthMfaCodeInvalid,
            },
            "invalid MFA confirmation or account attempt budget exhausted",
        ))
    }
}

fn looks_like_totp_code(code: &str) -> bool {
    totp::looks_like_code(code)
}

fn looks_like_recovery_code(code: &str) -> bool {
    recovery_codes::looks_like_code(code)
}

fn ensure_user_can_manage_mfa(user: &aster_drive_model::entities::user::Model) -> Result<()> {
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if !local::is_email_verified(user) {
        return Err(AsterError::auth_pending_activation(
            "account pending activation",
        ));
    }
    Ok(())
}

fn factor_info(model: mfa_factor::Model) -> MfaFactorInfo {
    MfaFactorInfo {
        id: model.id,
        method: model.method,
        name: model.name,
        enabled_at: model.enabled_at,
        last_used_at: model.last_used_at,
    }
}
