//! 认证服务子模块：`contact_verification`。

use aster_forge_db::transaction;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

use crate::config::branding;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::db::repository::{contact_verification_token_repo, user_email_claim_repo, user_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::flow::{AuthFlowState, contact_verification_snapshot};
use crate::services::{mail::outbox, mail::template::MailTemplatePayload};
use aster_drive_model::types::VerificationPurpose;
use aster_drive_model::types::user::UserEmailClaimKind;
use aster_forge_crypto as hash;
use aster_forge_mail::MailSupersede;

use super::shared::{
    email_exists_error, ensure_email_available, ensure_resend_allowed,
    is_active_verification_request_error, issue_contact_verification_token, mail_idempotency_key,
    map_user_email_db_err, password_reset_request_allowed, resend_allowed,
    update_password_in_connection,
};
use super::validation::{normalize_email, validate_password};
use super::{
    AuthUserInfo, ContactVerificationConfirmResult, PasswordResetRequestResult, UserAuditInfo,
    ensure_password_login_enabled, is_email_verified, user_audit_info,
};

/// Records a pending email change and mails its confirmation token to the new address.
///
/// The change only takes effect when the token is later confirmed; validation of the new address
/// (availability, local email policy) happens at request time, active-account status at both ends.
///
/// # Errors
/// Returns validation, policy, availability, or persistence errors.
pub async fn request_email_change(
    state: &impl MailRuntimeState,
    user_id: i64,
    new_email: &str,
) -> Result<AuthUserInfo> {
    tracing::debug!(user_id, "requesting email change");
    let normalized_email = normalize_email(new_email)?;
    let existing = user_repo::find_by_id(state.writer_db(), user_id).await?;

    if !existing.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if !is_email_verified(&existing) {
        return Err(AsterError::auth_pending_activation(
            "account must be activated before changing email",
        ));
    }
    if existing.email == normalized_email {
        return Err(AsterError::validation_error(
            "new email must be different from current email",
        ));
    }

    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(&normalized_email)?;
    ensure_email_available(state.writer_db(), &normalized_email, Some(existing.id)).await?;

    let policy = crate::config::auth_runtime::RuntimeContactVerificationPolicy::from_runtime_config(
        state.runtime_config(),
    );
    let site_name = branding::title_or_default(state.runtime_config());
    let txn = transaction::begin_write(state.writer_db()).await?;
    // Re-requesting the same pending address is a resend: its cooldown is decided on the
    // locked row so concurrent requests cannot both pass it.
    let existing = user_repo::lock_by_id(&txn, existing.id).await?;
    if existing.pending_email.as_deref() == Some(normalized_email.as_str()) {
        ensure_resend_allowed(state, &txn, existing.id, VerificationPurpose::ContactChange).await?;
    }
    // The pending address is claimed in this transaction; the claim's unique address, not the
    // pre-check above, decides a race with a registration or another account's change (#791).
    user_email_claim_repo::release(&txn, existing.id, UserEmailClaimKind::PendingEmail).await?;
    if !user_email_claim_repo::insert_if_unclaimed(
        &txn,
        existing.id,
        &normalized_email,
        UserEmailClaimKind::PendingEmail,
    )
    .await?
    {
        return Err(email_exists_error());
    }
    let mut active = existing.into_active_model();
    active.pending_email = Set(Some(normalized_email.clone()));
    active.updated_at = Set(Utc::now());
    let updated = active.update(&txn).await.map_err(map_user_email_db_err)?;
    let token = issue_contact_verification_token(
        &txn,
        updated.id,
        VerificationPurpose::ContactChange,
        &normalized_email,
        policy.contact_change_ttl_secs,
    )
    .await?;
    let key = mail_idempotency_key("contact-change", &hash::sha256_hex(token.as_bytes()))?;
    let payload =
        MailTemplatePayload::contact_change_confirmation(&updated.username, &token, &site_name);
    let request = payload.outbox_create(
        key,
        &normalized_email,
        Some(&updated.username),
        MailSupersede::Unsent,
    )?;
    outbox::enqueue(state, &txn, request).await?;
    transaction::commit(txn).await?;
    state.mail_outbox_wakeup().notify();

    tracing::debug!(
        user_id = updated.id,
        has_pending_email = updated.pending_email.is_some(),
        "requested email change"
    );
    Ok(AuthUserInfo::from(updated))
}

/// Re-issues the confirmation token for an already pending email change.
///
/// Honors the resend cooldown; returns `Ok(None)` when the resend was skipped (cooldown, an
/// active request, or a raced-away pending email) so callers can reply without leaking state.
///
/// # Errors
/// Returns validation, policy, availability, or persistence errors.
pub async fn resend_email_change(
    state: &impl MailRuntimeState,
    user_id: i64,
) -> Result<Option<UserAuditInfo>> {
    let user = user_repo::find_by_id(state.writer_db(), user_id).await?;
    let pending_email = user
        .pending_email
        .clone()
        .ok_or_else(|| AsterError::validation_error("no pending email change request"))?;

    if !user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if !is_email_verified(&user) {
        return Err(AsterError::auth_pending_activation(
            "account must be activated before changing email",
        ));
    }

    LocalEmailPolicy::from_runtime_config(state.runtime_config())
        .check_not_blocked(&pending_email)?;
    ensure_email_available(state.writer_db(), &pending_email, Some(user.id)).await?;
    let policy = crate::config::auth_runtime::RuntimeContactVerificationPolicy::from_runtime_config(
        state.runtime_config(),
    );
    let site_name = branding::title_or_default(state.runtime_config());

    let txn = transaction::begin_write(state.writer_db()).await?;
    // The cooldown is decided on the locked row so concurrent resends cannot both pass it; a
    // pending email that changed meanwhile is treated as a raced-away request.
    let locked = user_repo::lock_by_id(&txn, user.id).await?;
    if locked.pending_email.as_deref() != Some(pending_email.as_str()) {
        return Ok(None);
    }
    if !resend_allowed(state, &txn, user.id, VerificationPurpose::ContactChange).await? {
        tracing::debug!(
            user_id = user.id,
            "email change resend skipped due to cooldown"
        );
        return Ok(None);
    }
    let token = match issue_contact_verification_token(
        &txn,
        user.id,
        VerificationPurpose::ContactChange,
        &pending_email,
        policy.contact_change_ttl_secs,
    )
    .await
    {
        Ok(token) => token,
        Err(err) if is_active_verification_request_error(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    let key = mail_idempotency_key("contact-change", &hash::sha256_hex(token.as_bytes()))?;
    let payload =
        MailTemplatePayload::contact_change_confirmation(&user.username, &token, &site_name);
    let request = payload.outbox_create(
        key,
        &pending_email,
        Some(&user.username),
        MailSupersede::Unsent,
    )?;
    outbox::enqueue(state, &txn, request).await?;
    transaction::commit(txn).await?;
    state.mail_outbox_wakeup().notify();

    Ok(Some(user_audit_info(&user)))
}

/// Mails a single-use password reset token for an active, email-verified account.
///
/// Unknown emails, disabled accounts, and unverified accounts return `user: None` without an
/// error, so the response cannot be used to enumerate accounts. The cooldown check runs before
/// token issuance; a throttled or raced request still reports the account as auditable.
///
/// # Errors
/// Returns validation, policy, or persistence errors.
pub async fn request_password_reset(
    state: &impl MailRuntimeState,
    email: &str,
) -> Result<PasswordResetRequestResult> {
    ensure_password_login_enabled(state)?;
    tracing::debug!("requesting password reset");
    let normalized_email = normalize_email(email)?;
    let Some(user) = user_repo::find_by_email(state.writer_db(), &normalized_email).await? else {
        return Ok(PasswordResetRequestResult { user: None });
    };

    if !user.status.is_active() || !is_email_verified(&user) {
        return Ok(PasswordResetRequestResult { user: None });
    }

    let policy = crate::config::auth_runtime::RuntimeContactVerificationPolicy::from_runtime_config(
        state.runtime_config(),
    );
    let site_name = branding::title_or_default(state.runtime_config());
    let txn = transaction::begin_write(state.writer_db()).await?;
    // Eligibility and the cooldown are decided on the locked row, so two concurrent requests
    // cannot both pass the cooldown and send two mails, and a concurrent email change cannot
    // redirect the link to an address the account no longer owns.
    let user = match user_repo::lock_by_id(&txn, user.id).await {
        Ok(user) => user,
        Err(AsterError::RecordNotFound(_)) => return Ok(PasswordResetRequestResult { user: None }),
        Err(err) => return Err(err),
    };
    if !user.status.is_active() || !is_email_verified(&user) || user.email != normalized_email {
        return Ok(PasswordResetRequestResult { user: None });
    }
    if !password_reset_request_allowed(state, &txn, user.id).await? {
        tracing::debug!(
            user_id = user.id,
            "password reset request skipped due to cooldown"
        );
        return Ok(PasswordResetRequestResult {
            user: Some(user_audit_info(&user)),
        });
    }
    let token = match issue_contact_verification_token(
        &txn,
        user.id,
        VerificationPurpose::PasswordReset,
        &user.email,
        policy.password_reset_ttl_secs,
    )
    .await
    {
        Ok(token) => token,
        Err(err) if is_active_verification_request_error(&err) => {
            return Ok(PasswordResetRequestResult {
                user: Some(user_audit_info(&user)),
            });
        }
        Err(err) => return Err(err),
    };
    let key = mail_idempotency_key("password-reset", &hash::sha256_hex(token.as_bytes()))?;
    let payload = MailTemplatePayload::password_reset(&user.username, &token, &site_name);
    let request = payload.outbox_create(
        key,
        &user.email,
        Some(&user.username),
        MailSupersede::Unsent,
    )?;
    outbox::enqueue(state, &txn, request).await?;
    transaction::commit(txn).await?;
    state.mail_outbox_wakeup().notify();

    tracing::debug!(user_id = user.id, "enqueued password reset");
    Ok(PasswordResetRequestResult {
        user: Some(user_audit_info(&user)),
    })
}

/// Exchanges a single-use password reset token for a new password.
///
/// Consumption happens under a row lock inside one writer transaction together with the password
/// update and notification mail, so the link replays into "already used" instead of a second
/// change; all sessions are revoked by the shared update path.
///
/// # Errors
/// Returns invalid/expired/already-used token, policy, or persistence errors.
pub async fn confirm_password_reset(
    state: &impl MailRuntimeState,
    token: &str,
    new_password: &str,
) -> Result<AuthUserInfo> {
    ensure_password_login_enabled(state)?;
    tracing::debug!("confirming password reset");
    validate_password(new_password)?;

    let token_hash = hash::sha256_hex(token.as_bytes());
    let record =
        contact_verification_token_repo::find_by_token_hash(state.writer_db(), &token_hash)
            .await?
            .ok_or_else(|| {
                AsterError::contact_verification_invalid("password reset link is invalid")
            })?;

    if record.purpose != VerificationPurpose::PasswordReset {
        return Err(AsterError::contact_verification_invalid(
            "password reset link is invalid",
        ));
    }
    ensure_contact_verification_active(&record)?;

    let new_password_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(new_password)
        .await?
        .into_string();

    let txn = transaction::begin_write(state.writer_db()).await?;
    let existing_user = user_repo::lock_by_id(&txn, record.user_id).await?;
    if !existing_user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    if !is_email_verified(&existing_user) || existing_user.email != record.target {
        return Err(AsterError::contact_verification_invalid(
            "password reset request no longer exists",
        ));
    }

    let consumed =
        contact_verification_token_repo::mark_consumed_if_unused(&txn, record.id).await?;
    if !consumed {
        return Err(AsterError::contact_verification_invalid(
            "password reset link has already been used",
        ));
    }

    let updated = update_password_in_connection(&txn, existing_user, new_password_hash).await?;
    let site_name = branding::title_or_default(state.runtime_config());
    let key = mail_idempotency_key("password-reset-notice", &record.id.to_string())?;
    let payload = MailTemplatePayload::password_reset_notice(&updated.username, &site_name);
    let request = payload.outbox_create(
        key,
        &updated.email,
        Some(&updated.username),
        MailSupersede::Never,
    )?;
    outbox::enqueue(state, &txn, request).await?;
    transaction::commit(txn).await?;
    state.mail_outbox_wakeup().notify();
    tracing::debug!(
        user_id = updated.id,
        session_version = updated.session_version,
        "confirmed password reset"
    );
    Ok(AuthUserInfo::from(updated))
}

/// Confirms a single-use contact-verification token for activation or email change.
///
/// Password-reset tokens are rejected here; they must go through [`confirm_password_reset`].
/// Activation marks the current email verified, email change atomically swaps the address and
/// clears the pending marker; both are guarded by consume-if-unused under the account lock.
///
/// # Errors
/// Returns invalid/expired/already-used token, mismatched target, email-policy, or persistence
/// errors.
pub async fn confirm_contact_verification(
    state: &impl MailRuntimeState,
    token: &str,
) -> Result<ContactVerificationConfirmResult> {
    tracing::debug!("confirming contact verification");
    let token_hash = hash::sha256_hex(token.as_bytes());
    let record =
        contact_verification_token_repo::find_by_token_hash(state.writer_db(), &token_hash)
            .await?
            .ok_or_else(|| {
                AsterError::contact_verification_invalid("contact verification link is invalid")
            })?;

    ensure_contact_verification_active(&record)?;

    let target = record.target.clone();
    let purpose = record.purpose;
    let user_id = record.user_id;
    tracing::debug!(user_id, purpose = ?purpose, "loaded contact verification record");

    let txn = transaction::begin_write(state.writer_db()).await?;
    let existing_user = user_repo::lock_by_id(&txn, user_id).await?;
    if !existing_user.status.is_active() {
        return Err(AsterError::auth_forbidden("account is disabled"));
    }
    let username = existing_user.username.clone();
    let site_name = branding::title_or_default(state.runtime_config());
    let previous_email = (purpose == VerificationPurpose::ContactChange
        && existing_user.email != target)
        .then(|| existing_user.email.clone());
    if purpose == VerificationPurpose::PasswordReset {
        return Err(AsterError::contact_verification_invalid(
            "password reset token cannot be confirmed from this endpoint",
        ));
    }

    let now = Utc::now();
    let mut enqueued_notice = false;
    let consumed =
        contact_verification_token_repo::mark_consumed_if_unused(&txn, record.id).await?;
    if !consumed {
        return Err(AsterError::contact_verification_invalid(
            "contact verification link has already been used",
        ));
    }

    match purpose {
        VerificationPurpose::RegisterActivation => {
            if existing_user.email != target {
                return Err(AsterError::contact_verification_invalid(
                    "contact verification target mismatch",
                ));
            }

            if !is_email_verified(&existing_user) {
                let mut active = existing_user.into_active_model();
                active.email_verified_at = Set(Some(now));
                active.updated_at = Set(now);
                active
                    .update(&txn)
                    .await
                    .map_aster_err(AsterError::database_operation)?;
            }
        }
        VerificationPurpose::ContactChange => {
            // Issuance may predate an administrator's current deny policy.
            // Preserve allowlist grandfathering, but never grandfather a block.
            LocalEmailPolicy::from_runtime_config(state.runtime_config())
                .check_not_blocked(&target)?;
            if existing_user.email != target
                && existing_user.pending_email.as_deref() != Some(target.as_str())
            {
                return Err(AsterError::contact_verification_invalid(
                    "contact change request no longer exists",
                ));
            }

            ensure_email_available(&txn, &target, Some(existing_user.id)).await?;

            if existing_user.email != target {
                // Re-validate on the claim itself: the address is this account's only while it
                // still holds the pending claim. Anything else is a lost race and reports the
                // generic identity conflict; the rollback keeps the token and pending change.
                user_email_claim_repo::release(&txn, existing_user.id, UserEmailClaimKind::Email)
                    .await?;
                if !user_email_claim_repo::promote_pending(&txn, existing_user.id, &target).await? {
                    return Err(email_exists_error());
                }
                let mut active = existing_user.into_active_model();
                active.email = Set(target.clone());
                active.pending_email = Set(None);
                active.email_verified_at = Set(Some(now));
                active.updated_at = Set(now);
                active.update(&txn).await.map_err(map_user_email_db_err)?;
                if let Some(previous_email) = previous_email.as_deref() {
                    let key =
                        mail_idempotency_key("contact-change-notice", &record.id.to_string())?;
                    let payload = MailTemplatePayload::contact_change_notice(
                        &username,
                        previous_email,
                        &target,
                        &site_name,
                    );
                    let request = payload.outbox_create(
                        key,
                        previous_email,
                        Some(&username),
                        MailSupersede::Never,
                    )?;
                    outbox::enqueue(state, &txn, request).await?;
                    enqueued_notice = true;
                }
            }
        }
        VerificationPurpose::PasswordReset => {
            return Err(AsterError::contact_verification_invalid(
                "password reset token cannot be confirmed from this endpoint",
            ));
        }
    }
    transaction::commit(txn).await?;
    if enqueued_notice {
        state.mail_outbox_wakeup().notify();
    }

    tracing::debug!(user_id, purpose = ?purpose, "confirmed contact verification");
    Ok(ContactVerificationConfirmResult {
        purpose,
        user_id,
        target,
    })
}

/// Deletes expired contact-verification tokens; returns the number of removed rows.
pub async fn cleanup_expired_contact_verification_tokens(
    state: &impl SharedRuntimeState,
) -> Result<u64> {
    contact_verification_token_repo::delete_expired(state.writer_db()).await
}

/// Rejects any contact-verification record that is not currently in `RecoveryPending`.
///
/// Expired and already-consumed records map to their own dedicated error codes so the UI can
/// distinguish "request a new link" from "this link was replayed".
fn ensure_contact_verification_active(
    record: &aster_drive_model::entities::contact_verification_token::Model,
) -> Result<()> {
    match contact_verification_snapshot(record, Utc::now()).state {
        AuthFlowState::RecoveryPending => Ok(()),
        AuthFlowState::Expired => Err(AsterError::contact_verification_expired(
            "contact verification link has expired",
        )),
        AuthFlowState::Consumed => Err(AsterError::contact_verification_invalid(
            "contact verification link has already been used",
        )),
        _ => Err(AsterError::contact_verification_invalid(
            "contact verification flow is invalid",
        )),
    }
}
