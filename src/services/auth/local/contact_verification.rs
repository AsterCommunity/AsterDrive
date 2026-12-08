//! Contact verification on Forge's one-time verification tokens: register activation, password
//! reset and email change (#809), with the account-dependent sends deferred to the mail worker
//! (#806).
//!
//! An email address belongs to an account only once its ownership is confirmed: the unique index
//! on the normalized `users.email` is the one arbiter. A pending email change reserves nothing;
//! the address a confirmation writes lives only in the server-side token's target, and
//! `users.pending_email` merely shows the owner what they last asked for. Nothing resolves an
//! account by a pending address.
//!
//! Requests that would mail an account ([`requests`]) record their validated input and answer;
//! the mail worker resolves the account and decides eligibility and cooldowns on the locked row
//! ([`sends`]), so the request path does the same work for every address. Every write locks the
//! account row first, then the cooldown, then the token, in one `with_auth_transaction` call
//! (Forge's lock order), and mail is queued in the same transaction, so a rolled-back step sends
//! nothing and starts no cooldown.

mod links;
mod requests;
mod sends;

use aster_forge_auth::stage::Token;
use aster_forge_auth::verification::{LinkSecret, VerificationTarget};
use aster_forge_auth::{AccountId, with_auth_transaction};
use aster_forge_db::lock::Locked;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};

use aster_drive_model::entities::user;
use aster_drive_model::types::VerificationPurpose;

use crate::config::branding;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::db::repository::user_repo;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::mail::{outbox, template::MailTemplatePayload};

use super::shared::{email_exists_error, update_password_in_connection};
use super::validation::validate_password;
use super::{AuthUserInfo, ContactVerificationConfirmResult, ensure_password_login_enabled};

pub(super) use links::issue_activation_link;
pub use requests::{
    process_auth_mail_requests, request_email_change, request_password_reset, resend_email_change,
    resend_register_activation,
};

/// Expired tokens and finished cooldowns removed per cleanup pass, per table.
const CLEANUP_BATCH: u32 = 10_000;

/// Consumes a register-activation or email-change link.
///
/// Register activation marks the account email verified. An email change writes the token's
/// target to `users.email`: its unique index decides ownership, so when another account
/// confirmed the address first the confirmation fails with `auth.email_exists` and nothing
/// changes; the old address is notified. Password-reset links are not accepted here; they go
/// through [`confirm_password_reset`]. Unknown, expired, used and superseded links are one
/// answer.
///
/// # Errors
/// Returns invalid-link, disabled-account, email-policy, conflict or persistence errors.
pub async fn confirm_contact_verification(
    state: &impl SharedRuntimeState,
    token: &str,
) -> Result<ContactVerificationConfirmResult> {
    let invalid =
        || AsterError::contact_verification_invalid("contact verification link is invalid");
    let secret = LinkSecret::parse(token).ok_or_else(invalid)?;
    let tokens = &state.forge_stores().verification_tokens;
    let (purpose, found) = match tokens
        .find_link(&links::REGISTER_ACTIVATION, &secret)
        .await?
    {
        Some(found) => (VerificationPurpose::RegisterActivation, found),
        None => (
            VerificationPurpose::ContactChange,
            tokens
                .find_link(&links::CONTACT_CHANGE, &secret)
                .await?
                .ok_or_else(invalid)?,
        ),
    };
    let account = found.subject().account().ok_or_else(invalid)?;
    let site_name = branding::title_or_default(state.runtime_config());
    let result = with_auth_transaction(state.writer_db(), async |auth| -> Result<_> {
        // Both branches write the user row, so the decision serializes against concurrent
        // administrator writes and other confirmations.
        let txn = auth.transaction();
        let user = links::lock_active_user(&txn, account.get()).await?;
        let token = auth.account_locked(account).advance::<Token>();
        let record = tokens
            .consume_link_in(&token, found)
            .await?
            .ok_or_else(|| {
                AsterError::contact_verification_invalid(
                    "contact verification link has already been used",
                )
            })?;
        let target = record
            .target()
            .map(|target| target.value().to_owned())
            .ok_or_else(invalid)?;
        // The account row is locked: the confirmation is dated after the lock wait.
        let now = state.forge_stores().clock.now(&user)?;
        match purpose {
            VerificationPurpose::RegisterActivation => {
                if user.email != target {
                    return Err(AsterError::contact_verification_invalid(
                        "contact verification target mismatch",
                    ));
                }
                if user.email_verified_at.is_none() {
                    user::Entity::update_many()
                        .col_expr(user::Column::EmailVerifiedAt, Expr::value(Some(now)))
                        .col_expr(user::Column::UpdatedAt, Expr::value(now))
                        .filter(user::Column::Id.eq(user.id))
                        .exec(&token.transaction())
                        .await
                        .map_aster_err(AsterError::database_operation)?;
                }
            }
            VerificationPurpose::ContactChange => {
                confirm_email_change(state, &token, &user, &target, &site_name).await?;
            }
            VerificationPurpose::PasswordReset => return Err(invalid()),
        }
        Ok(ContactVerificationConfirmResult {
            purpose,
            user_id: user.id,
            target,
        })
    })
    .await?;
    tracing::debug!(
        user_id = result.user_id,
        purpose = ?result.purpose,
        "confirmed contact verification"
    );
    Ok(result)
}

/// Writes a confirmed email change: the local email policy is checked again (an address blocked
/// since the request never lands; allowlist grandfathering is kept), `users.email` takes the
/// target with its unique index arbitrating, the displayed pending address is cleared, and the
/// old address is notified.
async fn confirm_email_change(
    state: &impl SharedRuntimeState,
    token: &aster_forge_auth::AuthTxn<'_, Token, aster_forge_auth::stage::AccountHeld>,
    user: &Locked<'_, user::Model>,
    target: &str,
    site_name: &str,
) -> Result<()> {
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check_not_blocked(target)?;
    if user.email == target {
        return Ok(());
    }
    let now = state.forge_stores().clock.now(user)?;
    // Targeted update: only the contact fields change, so concurrent administrator writes to
    // other columns are kept.
    user::Entity::update_many()
        .col_expr(user::Column::Email, Expr::value(target.to_owned()))
        .col_expr(
            user::Column::PendingEmail,
            Expr::value(Option::<String>::None),
        )
        .col_expr(user::Column::EmailVerifiedAt, Expr::value(Some(now)))
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::Id.eq(user.id))
        .exec(&token.transaction())
        .await
        .map_err(map_confirmed_email_write_error)?;
    outbox::enqueue(
        &state.forge_stores().mail_outbox,
        &token.transaction(),
        &user.email,
        Some(&user.username),
        MailTemplatePayload::contact_change_notice(&user.username, &user.email, target, site_name),
    )
    .await?;
    Ok(())
}

/// Maps a failed write of a confirmed address to `users.email`. Its unique index is the one
/// arbiter of ownership: a unique violation, classified structurally, means another account
/// confirmed the address first, and the caller is asked to choose another one. Every other
/// failure keeps its database classification.
fn map_confirmed_email_write_error(error: sea_orm::DbErr) -> AsterError {
    let error = AsterError::from(error);
    if error.database_error_kind() == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint) {
        return email_exists_error();
    }
    error
}

/// Exchanges a single-use password reset link for a new password.
///
/// The link is consumed under the account lock in one transaction with the password update, the
/// revocation of every session and the notice mail, so a replayed link answers "invalid" instead
/// of changing the password twice. The link is accepted only while the account still owns the
/// address it was sent to.
///
/// # Errors
/// Returns invalid-link, disabled-account, policy or persistence errors.
pub async fn confirm_password_reset(
    state: &impl SharedRuntimeState,
    token: &str,
    new_password: &str,
) -> Result<AuthUserInfo> {
    ensure_password_login_enabled(state)?;
    validate_password(new_password)?;
    let invalid = || AsterError::contact_verification_invalid("password reset link is invalid");
    let secret = LinkSecret::parse(token).ok_or_else(invalid)?;
    let tokens = &state.forge_stores().verification_tokens;
    let found = tokens
        .find_link(&links::PASSWORD_RESET, &secret)
        .await?
        .ok_or_else(invalid)?;
    let account = found.subject().account().ok_or_else(invalid)?;
    let new_password_hash = state
        .runtime_config()
        .password_hash_runtime()
        .hash_password(new_password)
        .await?;
    let site_name = branding::title_or_default(state.runtime_config());
    let updated = with_auth_transaction(state.writer_db(), async |auth| -> Result<_> {
        let txn = auth.transaction();
        let user = links::lock_active_user(&txn, account.get()).await?;
        let token = auth.account_locked(account).advance::<Token>();
        let record = tokens
            .consume_link_in(&token, found)
            .await?
            .ok_or_else(invalid)?;
        let addressed_to_owner = record
            .target()
            .is_some_and(|target| target.value() == user.email);
        if !super::is_email_verified(&user) || !addressed_to_owner {
            return Err(AsterError::contact_verification_invalid(
                "password reset request no longer exists",
            ));
        }
        let updated =
            update_password_in_connection(&txn, user.into_row(), new_password_hash).await?;
        outbox::enqueue(
            &state.forge_stores().mail_outbox,
            &token.transaction(),
            &updated.email,
            Some(&updated.username),
            MailTemplatePayload::password_reset_notice(&updated.username, &site_name),
        )
        .await?;
        Ok(updated)
    })
    .await?;
    tracing::debug!(
        user_id = updated.id,
        session_version = updated.session_version,
        "confirmed password reset"
    );
    Ok(AuthUserInfo::from(updated))
}

/// Deletes expired verification tokens and finished send cooldowns; returns the number of rows
/// removed.
pub async fn cleanup_expired_verification_links(state: &impl SharedRuntimeState) -> Result<u64> {
    let stores = state.forge_stores();
    let limit = std::num::NonZeroU32::new(CLEANUP_BATCH).unwrap_or(std::num::NonZeroU32::MIN);
    let tokens = stores.verification_tokens.delete_expired(limit).await?;
    let cooldowns = stores.verification_cooldowns.delete_expired(limit).await?;
    Ok(tokens.saturating_add(cooldowns))
}

/// Revokes every verification token of a deleted account, after the deletion committed. The
/// account row is gone, so no request can lock it and issue a new token meanwhile; without this,
/// a link mailed before the deletion would name an id a later account may reuse. Failures are
/// logged: the tokens stay unusable while no account has the id.
pub async fn revoke_verification_tokens_of_deleted_account(
    state: &impl SharedRuntimeState,
    user_id: i64,
) {
    let tokens = &state.forge_stores().verification_tokens;
    let result = with_auth_transaction(state.writer_db(), async |auth| -> Result<u64> {
        let token = auth
            .account_locked(AccountId::new(user_id))
            .advance::<Token>();
        let subject = aster_forge_auth::verification::VerificationSubject::account_of(&token)?;
        Ok(tokens.revoke_subject_in(&token, &subject).await?)
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(
            user_id,
            error = %error,
            "failed to revoke the verification tokens of a deleted account"
        );
    }
}

/// The target of a link: the address the confirmation writes or checks.
fn link_target(address: &str) -> Result<VerificationTarget> {
    VerificationTarget::new(address).map_err(AsterError::from)
}

#[cfg(test)]
mod tests;
