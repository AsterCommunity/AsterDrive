//! MFA 登录 flow。

use aster_forge_db::transaction;
use chrono::{Duration, Utc};
use rand::RngExt;
use sea_orm::{ActiveValue::Set, ConnectionTrait};
use serde::Serialize;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::{
    auth_runtime::{RuntimeAuthPolicy, RuntimeEmailCodeLoginPolicy},
    branding, mail,
};
use crate::db::repository::{
    mfa_attempt_budget_repo, mfa_email_code_repo, mfa_factor_repo, mfa_login_flow_repo,
    mfa_recovery_code_repo, mfa_totp_setup_flow_repo, mfa_totp_used_step_repo, user_repo,
};
use crate::errors::{AsterError, Result, auth_mfa_failed_with_code};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::flow::{
    AuthFlowCommand, AuthFlowKind, AuthFlowSnapshot, AuthFlowState, AuthFlowTransitionError,
    plan_transition,
};
use crate::services::{
    auth::local,
    mail::audit as mail_audit,
    mail::sender,
    mail::template::{self, MailTemplatePayload},
    ops::audit,
    ops::audit::AuditRequestInfo,
};
use aster_drive_model::entities::{mfa_email_code, mfa_login_flow, user};
use aster_drive_model::types::{MfaFirstFactor, MfaMethod, MfaPersistentFactorMethod};
use aster_forge_utils::numbers::{i64_to_u64, u64_to_i64};

use super::{
    EMAIL_CODE_DIGITS, MFA_LOGIN_FLOW_TTL_SECS, MFA_MAX_ATTEMPTS, MfaEmailCodeSendResponse, budget,
    crypto, recovery_codes, totp,
};

/// Outcome of a verified first factor: session material, or a pending MFA challenge to answer.
#[derive(Debug)]
pub enum PrimaryLoginCompletion {
    /// No second factor configured; tokens were issued and the session is live.
    Authenticated(local::LoginResult),
    /// Second factor required; complete the login through the MFA challenge endpoints.
    MfaRequired(MfaChallengeStart),
}

/// Browser proof bound to an external-association MFA flow.
///
/// The raw token is deliberately kept out of `Debug` output; only its hash is persisted.
pub struct MfaBrowserBinding {
    /// Raw browser-proof token; must only be compared through its `TokenHash`.
    pub secret: String,
}
impl std::fmt::Debug for MfaBrowserBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MfaBrowserBinding { .. }")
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
    /// Opaque single-use flow token; must be presented verbatim on challenge verification.
    pub flow_token: String,
    /// Challenge lifetime in seconds.
    pub expires_in: u64,
    /// Second-factor methods available for this login, in dispatch order.
    pub methods: Vec<MfaMethod>,
    /// Browser proof for external-association flows; never serialized to the client.
    #[serde(skip)]
    pub browser_binding: Option<MfaBrowserBinding>,
}

/// Session material issued after a verified MFA challenge.
#[derive(Debug)]
pub struct MfaChallengeLoginResult {
    /// Short-lived bearer token for API calls.
    pub access_token: String,
    /// Long-lived refresh token bound to the new session row.
    pub refresh_token: String,
    /// Authenticated account primary key.
    pub user_id: i64,
    /// Whether the client must complete a forced password change before further use.
    pub password_change_required: bool,
}

struct MfaChallengeAttempt {
    user_id: i64,
    flow_id: Option<i64>,
    attempt_count: Option<i32>,
    result: Result<MfaChallengeLoginResult>,
}

enum PreparedEmailCodeVerification {
    Missing,
    Expired {
        record_id: i64,
    },
    Current {
        record_id: i64,
        code_hash: String,
        is_valid: bool,
    },
}

/// Completes an already-validated first factor by either persisting its browser session or
/// starting an MFA flow. The effective password-login policy determines the session restriction.
///
/// # Errors
/// Returns account-policy, challenge-persistence or token/session errors. Callers must not send
/// login cookies until this returns an authenticated result.
pub async fn complete_primary_login_or_start_mfa(
    state: &impl SharedRuntimeState,
    user: &user::Model,
    first_factor: MfaFirstFactor,
    return_path: Option<&str>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
    pending_link: Option<&crate::services::auth::external::PendingExternalLink>,
) -> Result<PrimaryLoginCompletion> {
    let methods = available_challenge_methods(state.writer_db(), state, user).await?;
    if methods.is_empty() {
        let txn = transaction::begin(state.writer_db()).await?;
        let current = user_repo::lock_by_id(&txn, user.id).await?;
        // First-factor verification can precede the transaction. Bind completion to exactly
        // that account generation (password rehash alone does not revoke it), and never authorize from its stale snapshot.
        if current.session_version != user.session_version || !current.status.is_active() {
            return Err(AsterError::auth_token_invalid(
                "account changed during login completion",
            ));
        }
        // A method list collected before this transaction is only a UI/dispatch snapshot.
        // Never complete a pending association if a second factor is now required.
        if !available_challenge_methods(&txn, state, &current)
            .await?
            .is_empty()
        {
            return Err(AsterError::auth_token_invalid(
                "authentication requirements changed; restart login",
            ));
        }
        let password_change_required = local::password_change_required_for_login(state, &current);
        if let Some(pending) = pending_link {
            crate::services::auth::external::complete_pending_link(
                &state.forge_stores().audit_logs,
                &txn,
                pending,
                &current,
                &AuditRequestInfo {
                    ip_address: ip_address.map(str::to_string),
                    user_agent: user_agent.map(str::to_string),
                },
            )
            .await?;
        }
        let (access_token, refresh_token) =
            local::issue_tokens_for_user(&txn, state, &current, ip_address, user_agent).await?;
        transaction::commit(txn).await?;
        return Ok(PrimaryLoginCompletion::Authenticated(local::LoginResult {
            access_token,
            refresh_token,
            user_id: user.id,
            password_change_required,
        }));
    }

    Ok(PrimaryLoginCompletion::MfaRequired(
        create_login_flow(
            state,
            user,
            first_factor,
            return_path,
            &AuditRequestInfo {
                ip_address: ip_address.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
            },
            methods,
            pending_link,
        )
        .await?,
    ))
}

/// Re-checks the password-login policy for password-initiated flows at verification time, so a
/// flow started before the policy switched off cannot complete afterwards.
fn ensure_first_factor_allowed(
    first_factor: MfaFirstFactor,
    password_login_enabled: bool,
) -> Result<()> {
    if first_factor != MfaFirstFactor::Password || password_login_enabled {
        return Ok(());
    }

    Err(crate::errors::auth_forbidden_with_code(
        ApiErrorCode::AuthPasswordLoginDisabled,
        "password login is disabled by administrator policy",
    ))
}

/// Persists a pending MFA login challenge bound to the account's current session version.
///
/// The returned flow token is stored only as a hash; when the challenge continues an external
/// association, the initiating browser proof is hashed into the record so moving the flow URL
/// to another browser cannot complete it.
///
/// # Errors
/// Returns persistence errors from creating the flow row.
pub async fn create_login_flow(
    state: &impl SharedRuntimeState,
    user: &user::Model,
    first_factor: MfaFirstFactor,
    return_path: Option<&str>,
    audit_info: &AuditRequestInfo,
    methods: Vec<MfaMethod>,
    pending_link: Option<&crate::services::auth::external::PendingExternalLink>,
) -> Result<MfaChallengeStart> {
    let flow_token = format!("mfa_{}", aster_forge_utils::id::new_short_token());
    let now = Utc::now();
    let ttl = u64_to_i64(MFA_LOGIN_FLOW_TTL_SECS, "mfa login flow ttl")?;
    mfa_login_flow_repo::create(
        state.writer_db(),
        mfa_login_flow::ActiveModel {
            flow_token_hash: Set(
                aster_forge_external_auth::normalize::token_hash(&flow_token).into(),
            ),
            user_id: Set(user.id),
            user_session_version: Set(user.session_version),
            first_factor: Set(first_factor),
            external_recovery_flow_id: Set(pending_link.map(|p| p.flow_id)),
            browser_binding_hash: Set(pending_link.map(|p| {
                aster_forge_external_auth::normalize::token_hash(&p.browser_pfoxum).into()
            })),
            return_path: Set(return_path.map(str::to_string)),
            ip_address: Set(audit_info.ip_address.clone()),
            user_agent: Set(audit_info.user_agent.clone()),
            attempt_count: Set(0),
            expires_at: Set(now + Duration::seconds(ttl)),
            consumed_at: Set(None),
            created_at: Set(now),
            ..Default::default()
        },
    )
    .await?;

    Ok(MfaChallengeStart {
        user_id: user.id,
        flow_token,
        expires_in: MFA_LOGIN_FLOW_TTL_SECS,
        methods,
        browser_binding: pending_link.map(|p| MfaBrowserBinding {
            secret: p.browser_pfoxum.clone(),
        }),
    })
}

/// Deletes expired MFA email codes, login flows, and TOTP setup flows; returns the total
/// number of removed rows.
pub async fn cleanup_expired_flows(state: &impl SharedRuntimeState) -> Result<u64> {
    let now = Utc::now();
    let email_codes = mfa_email_code_repo::cleanup_expired(state.writer_db(), now).await?;
    let login_flows = mfa_login_flow_repo::cleanup_expired(state.writer_db(), now).await?;
    let setup_flows = mfa_totp_setup_flow_repo::cleanup_expired(state.writer_db(), now).await?;
    Ok(email_codes + login_flows + setup_flows)
}

/// Generates and mails an 8-digit login code for a pending MFA flow.
///
/// The code is stored hashed, its resend cooldown is reserved inside the same transaction that
/// consumes any previous active code, and its lifetime is capped at the remaining flow
/// lifetime. A failed render or delivery consumes the just-created code so an undelivered code
/// can never be verified later.
///
/// # Errors
/// Returns flow-invalid, rate-limit, mail-configuration, or persistence errors.
pub async fn send_email_code(
    state: &impl MailRuntimeState,
    flow_token: &str,
    audit_info: &AuditRequestInfo,
    browser_proof: Option<&str>,
) -> Result<MfaEmailCodeSendResponse> {
    let normalized_flow_token = flow_token.trim();
    if normalized_flow_token.is_empty() {
        return Err(flow_invalid("missing MFA flow token"));
    }

    let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(state.runtime_config());
    if !email_code_policy_ready(state, &policy) {
        return Err(AsterError::mail_not_configured(
            "email code login requires mail configuration and auth settings",
        ));
    }

    let flow_token_hash: String =
        aster_forge_external_auth::normalize::token_hash(normalized_flow_token).into();
    let (_, preflight_user, _) = validate_email_code_send(
        state.writer_db(),
        state,
        &flow_token_hash,
        &policy,
        browser_proof,
        Utc::now(),
    )
    .await?;

    let code = generate_email_code();
    let code_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(&code)
        .await?;

    let txn = transaction::begin(state.writer_db()).await?;
    let result = async {
        mfa_attempt_budget_repo::lock_account(&txn, preflight_user.id).await?;
        let now = Utc::now();

        let (flow, user, effective_expires_in) =
            validate_email_code_send(&txn, state, &flow_token_hash, &policy, browser_proof, now)
                .await?;

        budget::reserve_email_send(
            &txn,
            user.id,
            now,
            u64_to_i64(policy.resend_cooldown_secs, "email code resend cooldown")?,
        )
        .await?;
        mfa_email_code_repo::consume_active_for_user(&txn, user.id, now).await?;
        let ttl = u64_to_i64(effective_expires_in, "email code ttl")?;
        let record = mfa_email_code_repo::create(
            &txn,
            mfa_email_code::ActiveModel {
                flow_id: Set(flow.id),
                user_id: Set(user.id),
                code_hash: Set(code_hash),
                expires_at: Set(now + Duration::seconds(ttl)),
                consumed_at: Set(None),
                created_at: Set(now),
                ..Default::default()
            },
        )
        .await?;
        Ok::<_, AsterError>((flow, user, record, effective_expires_in))
    }
    .await;

    let (flow, user, record, effective_expires_in) = match result {
        Ok(value) => {
            transaction::commit(txn).await?;
            value
        }
        Err(error) => {
            transaction::rollback(txn).await?;
            return Err(error);
        }
    };

    let payload = MailTemplatePayload::login_email_code(
        &user.username,
        &code,
        &branding::title_or_default(state.runtime_config()),
        &format_email_code_expires_in(effective_expires_in),
    );
    let stored = match payload.to_stored() {
        Ok(stored) => stored,
        Err(error) => {
            consume_email_code_after_mail_failure(state, record.id).await;
            return Err(error);
        }
    };
    let rendered = match template::render(state.runtime_config(), payload.template_code(), &stored)
    {
        Ok(rendered) => rendered,
        Err(error) => {
            consume_email_code_after_mail_failure(state, record.id).await;
            return Err(error);
        }
    };
    let template_code = payload.template_code();
    let subject = rendered.subject.clone();
    if let Err(error) = sender::send_rendered(
        state,
        aster_forge_mail::MailRecipient {
            address: user.email.clone(),
            display_name: Some(user.username.clone()),
        },
        rendered,
    )
    .await
    {
        let error_message = error.to_string();
        consume_email_code_after_mail_failure(state, record.id).await;
        mail_audit::log_delivery_failed_with_writer(
            state.audit_writer(),
            state.runtime_config(),
            mail_audit::MailAuditInput {
                actor_user_id: user.id,
                ip_address: audit_info.ip_address.as_deref(),
                user_agent: audit_info.user_agent.as_deref(),
                to_address: &user.email,
                to_name: Some(&user.username),
                template_code: template_code.as_str(),
                subject: Some(&subject),
                outbox_id: None,
                attempt_count: None,
                error: Some(&error_message),
            },
        )
        .await;
        return Err(error);
    }

    mail_audit::log_send(
        state,
        mail_audit::MailAuditInput {
            actor_user_id: user.id,
            ip_address: audit_info.ip_address.as_deref(),
            user_agent: audit_info.user_agent.as_deref(),
            to_address: &user.email,
            to_name: Some(&user.username),
            template_code: template_code.as_str(),
            subject: Some(&subject),
            outbox_id: None,
            attempt_count: None,
            error: None,
        },
    )
    .await;

    audit::log(
        state,
        &audit_info.to_context(user.id),
        audit::AuditAction::UserMfaEmailCodeSend,
        audit::AuditEntityType::MfaFactor,
        Some(flow.id),
        Some(MfaMethod::EmailCode.as_str()),
        audit::details(audit::MfaEmailCodeAuditDetails {
            method: MfaMethod::EmailCode,
            flow_id: flow.id,
            expires_in: effective_expires_in,
            resend_after: policy.resend_cooldown_secs,
        }),
    )
    .await;

    Ok(MfaEmailCodeSendResponse {
        expires_in: effective_expires_in,
        resend_after: policy.resend_cooldown_secs,
    })
}

/// Best-effort cleanup that consumes a just-created email code when mail preparation or
/// delivery failed; a failure to consume is logged, not propagated.
async fn consume_email_code_after_mail_failure(state: &impl SharedRuntimeState, record_id: i64) {
    if let Err(cleanup_error) =
        mfa_email_code_repo::consume(state.writer_db(), record_id, Utc::now()).await
    {
        tracing::warn!(
            mfa_email_code_id = record_id,
            error = %cleanup_error,
            "failed to consume email MFA code after mail delivery failure"
        );
    }
}

async fn validate_email_code_send<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    flow_token_hash: &str,
    policy: &RuntimeEmailCodeLoginPolicy,
    browser_proof: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<(mfa_login_flow::Model, user::Model, u64)> {
    let flow = mfa_login_flow_repo::find_by_flow_token_hash(db, flow_token_hash)
        .await?
        .ok_or_else(|| flow_invalid("MFA flow is invalid"))?;
    ensure_flow_active(&flow, now)?;
    ensure_mfa_browser(&flow, browser_proof)?;

    let user = user_repo::find_by_id(db, flow.user_id).await?;
    ensure_flow_user_valid(&user, &flow)?;
    let methods = available_challenge_methods(db, state, &user).await?;
    if !methods.contains(&MfaMethod::EmailCode) {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFactorRequired,
            "email code MFA is not available for this login flow",
        ));
    }

    budget::ensure_email_send_available(db, user.id, now).await?;
    if let Some(latest) = mfa_email_code_repo::find_latest_unconsumed_for_user(db, user.id).await? {
        let cooldown = u64_to_i64(policy.resend_cooldown_secs, "email code resend cooldown")?;
        let allowed_at = latest.created_at + Duration::seconds(cooldown);
        if allowed_at > now {
            let remaining = (allowed_at - now).num_seconds().max(1);
            return Err(AsterError::rate_limited(format!(
                "please wait {remaining} seconds before requesting another email code",
            )));
        }
    }

    let remaining_flow_secs = i64_to_u64(
        (flow.expires_at - now).num_seconds().max(1),
        "remaining MFA flow lifetime",
    )?;
    let effective_expires_in = policy.ttl_secs.min(remaining_flow_secs);
    Ok((flow, user, effective_expires_in))
}

/// Verifies a second factor and commits flow consumption and session creation in one writer
/// transaction. Restricted and unrestricted logins use the same connection-aware issuer.
///
/// # Errors
/// Returns the mapped factor/account rejection or original persistence/commit error. A failed
/// session insert rolls back factor consumption and flow completion and releases no credentials.
pub async fn verify_challenge(
    state: &impl SharedRuntimeState,
    flow_token: &str,
    method: MfaMethod,
    code: &str,
    audit_info: &AuditRequestInfo,
    browser_proof: Option<&str>,
) -> Result<MfaChallengeLoginResult> {
    let normalized_flow_token = flow_token.trim();
    if normalized_flow_token.is_empty() {
        return Err(flow_invalid("missing MFA flow token"));
    }

    let flow_token_hash: String =
        aster_forge_external_auth::normalize::token_hash(normalized_flow_token).into();
    let preflight_now = Utc::now();
    let preflight_flow =
        load_active_flow(state.writer_db(), &flow_token_hash, preflight_now).await?;
    ensure_mfa_browser(&preflight_flow, browser_proof)?;
    ensure_first_factor_allowed(
        preflight_flow.first_factor,
        RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).password_login_enabled,
    )?;
    let preflight_user = user_repo::find_by_id(state.writer_db(), preflight_flow.user_id).await?;
    ensure_flow_user_valid(&preflight_user, &preflight_flow)?;
    budget::ensure_available(
        state.writer_db(),
        preflight_user.id,
        budget::Purpose::Login,
        preflight_now,
    )
    .await?;
    let prepared_recovery =
        if method == MfaMethod::RecoveryCode && recovery_codes::looks_like_code(code) {
            recovery_codes::verify(state, state.writer_db(), preflight_user.id, code).await?
        } else {
            None
        };
    let prepared_email = if method == MfaMethod::EmailCode && looks_like_email_code(code) {
        prepare_email_code_verification(
            state.writer_db(),
            state,
            &preflight_flow,
            &preflight_user,
            code,
            preflight_now,
        )
        .await?
    } else {
        PreparedEmailCodeVerification::Missing
    };

    let txn = transaction::begin(state.writer_db()).await?;
    let attempt = async {
        let user = mfa_attempt_budget_repo::lock_account(&txn, preflight_user.id).await?;
        // Preflight can do expensive password-hash preparation without holding a transaction,
        // but it never admits an attempt. Only the locked current row authorizes verification.
        let flow = mfa_login_flow_repo::lock_for_verification(&txn, &flow_token_hash)
            .await?
            .ok_or_else(|| flow_invalid("MFA flow is invalid"))?;
        let now = Utc::now(); // Lock wait must not extend the flow or email-code lifetime.
        ensure_flow_active(&flow, now)?;
        ensure_mfa_browser(&flow, browser_proof)?;
        ensure_first_factor_allowed(
            flow.first_factor,
            RuntimeAuthPolicy::from_runtime_config(state.runtime_config()).password_login_enabled,
        )?;
        ensure_flow_user_valid(&user, &flow)?;
        budget::ensure_available(&txn, user.id, budget::Purpose::Login, now).await?;
        let user_id = user.id;

        let verified = match method {
            MfaMethod::Totp if totp::looks_like_code(code) => {
                verify_totp(&txn, state, &user, code, now).await?
            }
            MfaMethod::Totp => false,
            MfaMethod::RecoveryCode if recovery_codes::looks_like_code(code) => {
                if let Some(verified) = prepared_recovery.as_ref() {
                    recovery_codes::consume_verified(&txn, user.id, verified).await?
                } else {
                    false
                }
            }
            MfaMethod::RecoveryCode => false,
            MfaMethod::EmailCode if looks_like_email_code(code) => {
                match apply_email_code_verification(&txn, state, &flow, &user, &prepared_email, now)
                    .await
                {
                    Ok(verified) => verified,
                    Err(error)
                        if error.api_error_code_override()
                            == Some(ApiErrorCode::AuthMfaEmailCodeExpired) =>
                    {
                        return Ok(MfaChallengeAttempt {
                            user_id,
                            flow_id: Some(flow.id),
                            attempt_count: Some(flow.attempt_count),
                            result: Err(error),
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            MfaMethod::EmailCode => false,
        };

        if !verified {
            let account_exhausted =
                budget::record_failure(&txn, user.id, budget::Purpose::Login, now).await?;

            // Flow guard serializes admission. Conditional updates additionally fence the exact
            // admitted snapshot so a future caller cannot silently exceed the persisted budget.
            let transition = plan_transition(
                &mfa_flow_snapshot(&flow),
                AuthFlowCommand::RecordFailure {
                    expected_revision: 0,
                },
                now,
            )
            .map_err(map_mfa_flow_transition_error)?;
            let next_attempt_count = i32::try_from(transition.attempt_count)
                .map_err(|_| AsterError::internal_error("MFA attempt count overflow"))?;
            let budget_exhausted = transition.state == AuthFlowState::Failed;
            let consume_at = budget_exhausted.then_some(now);
            match mfa_login_flow_repo::increment_attempts(
                &txn,
                flow.id,
                flow.attempt_count,
                MFA_MAX_ATTEMPTS as i32,
                now,
                consume_at,
            )
            .await?
            {
                true => {}
                false => return Err(flow_invalid("MFA attempt lost its lifecycle fence")),
            }
            let error = if budget_exhausted || account_exhausted {
                auth_mfa_failed_with_code(
                    ApiErrorCode::AuthMfaAttemptsExceeded,
                    "MFA attempts exceeded",
                )
            } else {
                code_invalid()
            };
            return Ok::<_, AsterError>(MfaChallengeAttempt {
                user_id,
                flow_id: Some(flow.id),
                attempt_count: Some(next_attempt_count),
                result: Err(error),
            });
        }

        budget::reset(&txn, user.id, budget::Purpose::Login, now).await?;
        if !mfa_login_flow_repo::consume(
            &txn,
            flow.id,
            flow.attempt_count,
            MFA_MAX_ATTEMPTS as i32,
            now,
        )
        .await?
        {
            return Err(flow_invalid("MFA flow has already been consumed"));
        }

        if let Some(flow_id) = flow.external_recovery_flow_id {
            crate::services::auth::external::complete_pending_link(
                &state.forge_stores().audit_logs,
                &txn,
                &crate::services::auth::external::PendingExternalLink {
                    flow_id,
                    browser_pfoxum: browser_proof.unwrap_or_default().to_string(),
                },
                &user,
                audit_info,
            )
            .await?;
        }
        let password_change_required = local::password_change_required_for_login(state, &user);
        let (access_token, refresh_token) = local::issue_tokens_for_user(
            &txn,
            state,
            &user,
            flow.ip_address.as_deref(),
            flow.user_agent.as_deref(),
        )
        .await?;
        Ok::<_, AsterError>(MfaChallengeAttempt {
            user_id,
            flow_id: Some(flow.id),
            attempt_count: Some(flow.attempt_count),
            result: Ok(MfaChallengeLoginResult {
                access_token,
                refresh_token,
                user_id,
                password_change_required,
            }),
        })
    }
    .await?;

    match attempt.result {
        Ok(result) => {
            transaction::commit(txn).await?;
            let audit_ctx = audit_info.to_context(result.user_id);
            let details = audit::details(audit::MfaChallengeAuditDetails {
                method,
                flow_id: attempt.flow_id,
                attempt_count: attempt.attempt_count,
                password_change_required: Some(result.password_change_required),
                failure_reason: None,
            });
            audit::log_with_details(
                state,
                &audit_ctx,
                audit::AuditAction::UserMfaChallengeSuccess,
                audit::AuditEntityType::MfaFactor,
                None,
                Some(method.as_str()),
                || details.clone(),
            )
            .await;
            Ok(result)
        }
        Err(error) => {
            if matches!(
                error.api_error_code_override(),
                Some(
                    ApiErrorCode::AuthMfaCodeInvalid
                        | ApiErrorCode::AuthMfaAttemptsExceeded
                        | ApiErrorCode::AuthMfaEmailCodeExpired
                )
            ) {
                transaction::commit(txn).await?;
                let audit_ctx = audit_info.to_context(attempt.user_id);
                let failure_reason = error
                    .api_error_code_override()
                    .map(|code| code.as_str())
                    .unwrap_or("mfa_failed");
                let details = audit::details(audit::MfaChallengeAuditDetails {
                    method,
                    flow_id: attempt.flow_id,
                    attempt_count: attempt.attempt_count,
                    password_change_required: None,
                    failure_reason: Some(failure_reason),
                });
                audit::log_with_details(
                    state,
                    &audit_ctx,
                    audit::AuditAction::UserMfaChallengeFailed,
                    audit::AuditEntityType::MfaFactor,
                    None,
                    Some(method.as_str()),
                    || details.clone(),
                )
                .await;
            } else {
                transaction::rollback(txn).await?;
            }
            Err(error)
        }
    }
}

async fn verify_totp<C: sea_orm::ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user: &user::Model,
    code: &str,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    let Some(factor) = mfa_factor_repo::find_totp_for_user(db, user.id).await? else {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFactorRequired,
            "TOTP factor is not enabled",
        ));
    };
    let aad = crypto::factor_aad(user.id, MfaPersistentFactorMethod::Totp.as_str());
    let secret = crypto::decrypt_secret(
        &state.config().auth.mfa_secret_key,
        aad.as_bytes(),
        &factor.secret_ciphertext,
    )?;
    let verified = match totp::verify_code_matching_step(&secret, code, now)? {
        Some(step) => {
            let step = aster_forge_utils::numbers::u64_to_i64(step, "totp time step")?;
            // 同一验证码只能完成一次登录挑战；跨 flow 重放在此拒绝。
            if !mfa_totp_used_step_repo::record_used_step(db, factor.id, step, now).await? {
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
    };
    if verified {
        mfa_factor_repo::touch_last_used(db, factor.id, now).await?;
    }
    Ok(verified)
}

async fn load_active_flow<C: ConnectionTrait>(
    db: &C,
    flow_token_hash: &str,
    now: chrono::DateTime<Utc>,
) -> Result<mfa_login_flow::Model> {
    let flow = mfa_login_flow_repo::find_by_flow_token_hash(db, flow_token_hash)
        .await?
        .ok_or_else(|| flow_invalid("MFA flow is invalid"))?;
    ensure_flow_active(&flow, now)?;
    Ok(flow)
}

async fn prepare_email_code_verification<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    flow: &mfa_login_flow::Model,
    user: &user::Model,
    code: &str,
    now: chrono::DateTime<Utc>,
) -> Result<PreparedEmailCodeVerification> {
    let code = code.trim();
    ensure_email_code_method_available(db, state, user).await?;

    let Some(record) =
        mfa_email_code_repo::find_latest_unconsumed_for_flow(db, flow.id, user.id).await?
    else {
        return Ok(PreparedEmailCodeVerification::Missing);
    };

    if record.expires_at <= now {
        return Ok(PreparedEmailCodeVerification::Expired {
            record_id: record.id,
        });
    }

    let is_valid = state
        .runtime_config()
        .password_hash_runtime()
        .verify_password(code, &record.code_hash)
        .await?
        .is_valid;

    Ok(PreparedEmailCodeVerification::Current {
        record_id: record.id,
        code_hash: record.code_hash,
        is_valid,
    })
}

async fn apply_email_code_verification<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    flow: &mfa_login_flow::Model,
    user: &user::Model,
    prepared: &PreparedEmailCodeVerification,
    now: chrono::DateTime<Utc>,
) -> Result<bool> {
    ensure_email_code_method_available(db, state, user).await?;

    let Some(record) =
        mfa_email_code_repo::find_latest_unconsumed_for_flow(db, flow.id, user.id).await?
    else {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaEmailCodeRequired,
            "email code has not been requested",
        ));
    };

    if record.expires_at <= now {
        mfa_email_code_repo::consume(db, record.id, now).await?;
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaEmailCodeExpired,
            "email code has expired",
        ));
    }

    match prepared {
        PreparedEmailCodeVerification::Missing => Ok(false),
        PreparedEmailCodeVerification::Expired { record_id } => {
            if record.id == *record_id {
                mfa_email_code_repo::consume(db, record.id, now).await?;
                Err(auth_mfa_failed_with_code(
                    ApiErrorCode::AuthMfaEmailCodeExpired,
                    "email code has expired",
                ))
            } else {
                Ok(false)
            }
        }
        PreparedEmailCodeVerification::Current {
            record_id,
            code_hash,
            is_valid,
        } if record.id == *record_id && record.code_hash == *code_hash => {
            if *is_valid {
                mfa_email_code_repo::consume(db, record.id, now).await
            } else {
                Ok(false)
            }
        }
        PreparedEmailCodeVerification::Current { .. } => Ok(false),
    }
}

async fn ensure_email_code_method_available<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user: &user::Model,
) -> Result<()> {
    // 邮箱验证码是登录 challenge 方法，不是持久化 factor。
    // 每次校验前都重新确认策略可用，避免管理员关闭配置后旧 flow 继续使用 email code。
    let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(state.runtime_config());
    if !email_code_policy_ready(state, &policy) {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFactorRequired,
            "email code MFA is not available",
        ));
    }
    let methods = available_challenge_methods(db, state, user).await?;
    if !methods.contains(&MfaMethod::EmailCode) {
        return Err(auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaFactorRequired,
            "email code MFA is not available for this login flow",
        ));
    }
    Ok(())
}

async fn available_challenge_methods<C: ConnectionTrait>(
    db: &C,
    state: &impl SharedRuntimeState,
    user: &user::Model,
) -> Result<Vec<MfaMethod>> {
    // Challenge method 是“这次登录可以怎么过第二步”，范围比持久化 factor 更宽。
    // TOTP 来自 `mfa_factors`；恢复码和邮箱验证码分别来自独立表/运行时策略。
    let totp_enabled = mfa_factor_repo::find_totp_for_user(db, user.id)
        .await?
        .is_some();
    let recovery_available = if totp_enabled {
        mfa_recovery_code_repo::count_unused_for_user(db, user.id).await? > 0
    } else {
        false
    };
    let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(state.runtime_config());
    let email_available = local::is_email_verified(user)
        && email_code_policy_ready(state, &policy)
        && (!totp_enabled || policy.allow_totp_fallback);

    let mut methods = Vec::new();
    if totp_enabled {
        methods.push(MfaMethod::Totp);
        if recovery_available {
            methods.push(MfaMethod::RecoveryCode);
        }
    }
    if email_available {
        methods.push(MfaMethod::EmailCode);
    }
    Ok(methods)
}

fn email_code_policy_ready(
    state: &impl SharedRuntimeState,
    policy: &RuntimeEmailCodeLoginPolicy,
) -> bool {
    policy.enabled && mail::runtime_mail_settings(state.runtime_config()).is_ready_for_delivery()
}

fn generate_email_code() -> String {
    // rand::rng() returns ThreadRng, which implements CryptoRng and is seeded from the OS.
    let mut rng = rand::rng();
    (0..EMAIL_CODE_DIGITS)
        .map(|_| char::from(b'0' + rng.random_range(0_u8..10_u8)))
        .collect()
}

fn looks_like_email_code(code: &str) -> bool {
    let trimmed = code.trim();
    trimmed.len() == EMAIL_CODE_DIGITS && trimmed.bytes().all(|byte| byte.is_ascii_digit())
}

fn format_email_code_expires_in(ttl_secs: u64) -> String {
    if ttl_secs.is_multiple_of(60) {
        let minutes = ttl_secs / 60;
        if minutes == 1 {
            "1 minute".to_string()
        } else {
            format!("{minutes} minutes")
        }
    } else if ttl_secs == 1 {
        "1 second".to_string()
    } else {
        format!("{ttl_secs} seconds")
    }
}

/// Normal MFA retains its existing bearer-flow behavior. An association challenge additionally
/// requires the initiating browser proof; moving its flow URL cannot change authentication methods.
/// Enforces the browser binding on external-association MFA flows.
///
/// Normal MFA flows accept any browser (bearer-token semantics); an association flow requires
/// the proof matching the hash recorded at challenge creation.
fn ensure_mfa_browser(flow: &mfa_login_flow::Model, proof: Option<&str>) -> Result<()> {
    match (
        flow.external_recovery_flow_id,
        flow.browser_binding_hash.as_deref(),
        proof,
    ) {
        (None, None, _) => Ok(()),
        (Some(_), Some(expected), Some(proof))
            if aster_forge_external_auth::normalize::token_hash(proof) == expected =>
        {
            Ok(())
        }
        _ => Err(flow_invalid(
            "MFA association requires its initiating browser",
        )),
    }
}

/// Derives flow state and rejects anything that is not an unconsumed, unexpired,
/// attempt-budgeted `SecondFactorPending` flow.
fn ensure_flow_active(flow: &mfa_login_flow::Model, now: chrono::DateTime<Utc>) -> Result<()> {
    // A snapshot alone is not concurrency control. Verification holds the database flow guard
    // before using this derived state, then conditionally consumes the same attempt count.
    plan_transition(
        &mfa_flow_snapshot(flow),
        AuthFlowCommand::Transition {
            expected_revision: 0,
            to: AuthFlowState::Authenticated,
        },
        now,
    )
    .map(|_| ())
    .map_err(map_mfa_flow_transition_error)
}

/// Projects a persisted MFA login flow into the shared flow vocabulary.
///
/// There is no persisted revision column, so revision is pinned to 0 and every command is
/// planned against that constant; concurrency is enforced by the database row locks instead.
fn mfa_flow_snapshot(flow: &mfa_login_flow::Model) -> AuthFlowSnapshot {
    AuthFlowSnapshot {
        flow_id: format!("mfa-login:{}", flow.id),
        kind: AuthFlowKind::MfaLogin,
        state: if flow.consumed_at.is_some() {
            AuthFlowState::Consumed
        } else {
            AuthFlowState::SecondFactorPending
        },
        // There is no persisted revision column for this typed flow.
        revision: 0,
        attempt_count: u32::try_from(flow.attempt_count).unwrap_or(u32::MAX),
        max_attempts: Some(MFA_MAX_ATTEMPTS),
        expires_at: flow.expires_at,
    }
}

fn map_mfa_flow_transition_error(error: AuthFlowTransitionError) -> AsterError {
    match error {
        AuthFlowTransitionError::Expired => {
            auth_mfa_failed_with_code(ApiErrorCode::AuthMfaFlowExpired, "MFA flow has expired")
        }
        AuthFlowTransitionError::AttemptBudgetExhausted
        | AuthFlowTransitionError::Terminal(AuthFlowState::Failed) => auth_mfa_failed_with_code(
            ApiErrorCode::AuthMfaAttemptsExceeded,
            "MFA attempts exceeded",
        ),
        AuthFlowTransitionError::Terminal(_) => flow_invalid("MFA flow has already been consumed"),
        AuthFlowTransitionError::IllegalTransition { .. }
        | AuthFlowTransitionError::RevisionConflict { .. } => {
            flow_invalid("MFA flow transition is invalid")
        }
    }
}

/// Confirms the challenge's account is still usable and unchanged since the flow started:
/// active status, verified email, and a session version matching the flow record.
fn ensure_flow_user_valid(user: &user::Model, flow: &mfa_login_flow::Model) -> Result<()> {
    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if !local::is_email_verified(user) {
        return Err(AsterError::auth_pending_activation(
            "account pending activation",
        ));
    }
    if user.session_version != flow.user_session_version {
        return Err(flow_invalid("MFA flow session version is stale"));
    }
    Ok(())
}

fn code_invalid() -> AsterError {
    auth_mfa_failed_with_code(ApiErrorCode::AuthMfaCodeInvalid, "invalid MFA code")
}

fn flow_invalid(message: impl Into<String>) -> AsterError {
    auth_mfa_failed_with_code(ApiErrorCode::AuthMfaFlowInvalid, message)
}

#[cfg(test)]
mod policy_tests {
    use super::ensure_first_factor_allowed;
    use crate::api::api_error_code::ApiErrorCode;
    use aster_drive_model::types::MfaFirstFactor;

    #[test]
    fn password_first_factor_is_rejected_when_disabled() {
        let error = ensure_first_factor_allowed(MfaFirstFactor::Password, false)
            .expect_err("password MFA flow must be rejected after policy is disabled");
        assert_eq!(
            error.api_error_code(),
            ApiErrorCode::AuthPasswordLoginDisabled
        );
    }

    #[test]
    fn external_first_factor_remains_allowed_when_password_is_disabled() {
        assert!(ensure_first_factor_allowed(MfaFirstFactor::ExternalAuth, false).is_ok());
    }
}
