//! The request side of account mail (#806): what a client asks for is validated and recorded,
//! nothing more, and the mail worker ([`process_auth_mail_requests`]) does the account-dependent
//! work later.
//!
//! | Request | Request path (every input that passes validation) |
//! |---|---|
//! | password reset | count the waiting requests, insert one `auth_mail_requests` row |
//! | activation resend | count the waiting requests, insert one row |
//! | email change (signed in) | lock the requester's row, start their cooldown, show the pending address, insert one row |
//!
//! Known, eligible, cooling-down, ineligible and unknown addresses therefore take the same path:
//! whether an account owns the address is decided only by the worker, on the locked account row,
//! where the cooldowns and the "no mail to an address the account no longer owns" rule hold as
//! before. The per-IP `auth` rate-limit tier in front bounds how fast rows arrive; past
//! [`MAX_WAITING_REQUESTS`] waiting rows new requests are dropped (logged) with the same answer.

use aster_forge_auth::stage::{Account, AccountHeld, Cooldown};
use aster_forge_auth::verification::{CooldownDecision, CooldownSubject, VerificationSubject};
use aster_forge_auth::{AccountId, AuthTxn, with_auth_transaction};
use aster_forge_db::lock::Locked;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};

use aster_drive_model::entities::{auth_mail_request, user};
use aster_drive_model::types::AuthMailRequestKind;

use super::links::{CONTACT_CHANGE, cooldown_period, lock_active_user};
use super::sends;
use crate::config::auth_runtime::RuntimeContactVerificationPolicy;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::db::repository::{auth_mail_request_repo, user_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::{
    UserAuditInfo, ensure_password_login_enabled, is_email_verified,
};
use crate::services::ops::audit::{self, AuditRequestInfo};

/// Waiting requests above which new ones are dropped, so the table cannot be flooded while the
/// worker is down.
const MAX_WAITING_REQUESTS: u64 = 10_000;
/// Requests the worker takes per batch.
const WORKER_BATCH: u64 = 64;

/// Records a password reset request for `email`. The answer never depends on whether an account
/// owns the address; the worker mails the reset link when one does and may receive it.
///
/// # Errors
/// Returns the disabled-password-login policy error, a validation error for a malformed address,
/// or persistence errors.
pub async fn request_password_reset(
    state: &impl SharedRuntimeState,
    email: &str,
    request_info: &AuditRequestInfo,
) -> Result<()> {
    ensure_password_login_enabled(state)?;
    let address = NormalizedEmail::parse(email)?;
    record_anonymous(
        state,
        AuthMailRequestKind::PasswordReset,
        address.into_string(),
        request_info,
    )
    .await
}

/// Records an activation resend for the account `identifier` (username or email) names. The
/// answer never depends on the account; the worker mails the link when it is still unactivated.
///
/// # Errors
/// Returns the disabled-password-login policy error, a validation error for an empty
/// identifier, or persistence errors.
pub async fn resend_register_activation(
    state: &impl SharedRuntimeState,
    identifier: &str,
    request_info: &AuditRequestInfo,
) -> Result<()> {
    ensure_password_login_enabled(state)?;
    let identifier = identifier.trim();
    if identifier.is_empty() || identifier.len() > MAX_IDENTIFIER_BYTES {
        return Err(AsterError::validation_error("identifier is invalid"));
    }
    record_anonymous(
        state,
        AuthMailRequestKind::ActivationResend,
        identifier.to_owned(),
        request_info,
    )
    .await
}

/// Longest identifier recorded (the address column's width).
const MAX_IDENTIFIER_BYTES: usize = 255;

/// Starts an email change of the signed-in account to `new_email`.
///
/// The answer never reveals whether the address is registered: the worker sends a confirmation
/// link to a free address and a notice to an address another account owns. Nothing is
/// reserved: whoever confirms an address first owns it. The account's own cooldown refuses a
/// request with `rate_limited`; the address's cooldown, shared by every account, is decided by
/// the worker and skips the mail silently.
///
/// # Errors
/// Returns validation, local email policy, disabled or unactivated account, cooldown or
/// persistence errors.
pub async fn request_email_change(
    state: &impl SharedRuntimeState,
    user_id: i64,
    new_email: &str,
) -> Result<UserAuditInfo> {
    let address = NormalizedEmail::parse(new_email)?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(address.as_str())?;
    let step = with_auth_transaction(state.writer_db(), async |auth| -> Result<_> {
        let txn = auth.transaction();
        let user = lock_active_user(&txn, user_id).await?;
        let account = auth.account_locked(AccountId::new(user.id));
        record_email_change(state, account, &user, &address).await
    })
    .await?;
    match step {
        EmailChangeStep::Requested(user) => Ok(user),
        EmailChangeStep::CoolingDown(retry_after) => Err(AsterError::rate_limited(format!(
            "please wait {retry_after} seconds before requesting another email change"
        ))),
    }
}

/// Requests the pending email change again. `None` when no change is pending, the account's
/// cooldown is running, or the change was confirmed or replaced before the account row was
/// locked, so the answer does not reveal which. Like the confirmation, it accepts
/// a pending address the allowlist no longer covers and refuses a blocked one.
///
/// # Errors
/// As [`request_email_change`], except the cooldown.
pub async fn resend_email_change(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<Option<UserAuditInfo>> {
    let user = user_repo::find_by_id(state.writer_db(), user_id).await?;
    let Some(pending_email) = user.pending_email else {
        return Ok(None);
    };
    let address = NormalizedEmail::parse(&pending_email)?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config())
        .check_not_blocked(address.as_str())?;
    aster_forge_db::pause_point!("email_change.resend.found");
    with_auth_transaction(state.writer_db(), async |auth| -> Result<_> {
        let txn = auth.transaction();
        let user = lock_active_user(&txn, user_id).await?;
        if user.pending_email.as_deref() != Some(pending_email.as_str()) {
            return Ok(None);
        }
        let account = auth.account_locked(AccountId::new(user.id));
        Ok(
            match record_email_change(state, account, &user, &address).await? {
                EmailChangeStep::Requested(user) => Some(user),
                EmailChangeStep::CoolingDown(_) => None,
            },
        )
    })
    .await
}

/// One email change request, decided inside the transaction.
enum EmailChangeStep {
    Requested(UserAuditInfo),
    CoolingDown(u64),
}

/// Records the request of the locked account `user` to change to `address`, which the caller
/// checked against the local email policy, and starts the account's cooldown.
async fn record_email_change(
    state: &impl SharedRuntimeState,
    account: AuthTxn<'_, Account, AccountHeld>,
    user: &Locked<'_, user::Model>,
    address: &NormalizedEmail,
) -> Result<EmailChangeStep> {
    if !is_email_verified(user) {
        return Err(AsterError::auth_pending_activation(
            "account must be activated before changing email",
        ));
    }
    if user.email == address.as_str() {
        return Err(AsterError::validation_error(
            "new email must be different from current email",
        ));
    }
    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let subject = VerificationSubject::account_of(&account)?;
    let cooling = account.advance::<Cooldown>();
    if let CooldownDecision::CoolingDown { retry_after } = state
        .forge_stores()
        .verification_cooldowns
        .try_start_in(
            &cooling,
            &CONTACT_CHANGE,
            &[CooldownSubject::Subject(&subject)],
            cooldown_period(policy.resend_cooldown_secs)?,
        )
        .await?
    {
        return Ok(EmailChangeStep::CoolingDown(retry_after.as_secs().max(1)));
    }
    let txn = cooling.transaction();
    // The account row is locked: the request is dated after the lock wait.
    let now = state.forge_stores().clock.now(user)?;
    // Targeted update: only the displayed pending address changes.
    user::Entity::update_many()
        .col_expr(
            user::Column::PendingEmail,
            Expr::value(Some(address.as_str().to_owned())),
        )
        .col_expr(user::Column::UpdatedAt, Expr::value(now))
        .filter(user::Column::Id.eq(user.id))
        .exec(&txn)
        .await
        .map_aster_err(AsterError::database_operation)?;
    auth_mail_request_repo::create(
        &txn,
        request_row(
            AuthMailRequestKind::EmailChange,
            Some(user.id),
            address.as_str().to_owned(),
            &AuditRequestInfo {
                ip_address: None,
                user_agent: None,
            },
            now,
        ),
    )
    .await?;
    Ok(EmailChangeStep::Requested(UserAuditInfo {
        id: user.id,
        username: user.username.clone(),
    }))
}

async fn record_anonymous(
    state: &impl SharedRuntimeState,
    kind: AuthMailRequestKind,
    address: String,
    request_info: &AuditRequestInfo,
) -> Result<()> {
    let db = state.writer_db();
    if auth_mail_request_repo::count(db).await? >= MAX_WAITING_REQUESTS {
        tracing::warn!(
            kind = ?kind,
            "dropped an account mail request: too many requests are waiting for the mail worker"
        );
        return Ok(());
    }
    // The insert locks no existing row: nothing after the reading waits for one.
    let now = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    auth_mail_request_repo::create(db, request_row(kind, None, address, request_info, now)).await
}

fn request_row(
    kind: AuthMailRequestKind,
    user_id: Option<i64>,
    address: String,
    request_info: &AuditRequestInfo,
    now: DateTime<Utc>,
) -> auth_mail_request::ActiveModel {
    auth_mail_request::ActiveModel {
        kind: Set(kind),
        user_id: Set(user_id),
        address: Set(address),
        ip_address: Set(request_info.ip_address.clone()),
        user_agent: Set(request_info.user_agent.clone()),
        created_at: Set(now),
        ..Default::default()
    }
}

/// Processes the waiting account-mail requests, oldest first; returns how many it took. Each
/// request is resolved and sent (or skipped) in its own transaction that also deletes it, so a
/// request is processed at most once even with several workers. A request that fails is logged
/// and dropped: its sender asks again.
///
/// # Errors
/// Only reading the waiting requests fails the pass.
pub async fn process_auth_mail_requests(state: &impl SharedRuntimeState) -> Result<u64> {
    let mut processed = 0_u64;
    loop {
        let batch = auth_mail_request_repo::oldest(state.writer_db(), WORKER_BATCH).await?;
        let full = u64::try_from(batch.len()).unwrap_or(u64::MAX) >= WORKER_BATCH;
        for request in batch {
            processed += 1;
            process_one(state, request).await;
        }
        if !full {
            return Ok(processed);
        }
    }
}

async fn process_one(state: &impl SharedRuntimeState, request: auth_mail_request::Model) {
    let request_info = AuditRequestInfo {
        ip_address: request.ip_address.clone(),
        user_agent: request.user_agent.clone(),
    };
    match sends::send(state, &request).await {
        Ok(sends::Sent::PasswordReset(Some(user))) => {
            audit::log(
                state,
                &request_info.to_context(user.id),
                audit::AuditAction::UserRequestPasswordReset,
                audit::AuditEntityType::User,
                Some(user.id),
                Some(&user.username),
                None,
            )
            .await;
        }
        Ok(sends::Sent::ActivationResend(outcome)) => {
            state.metrics().record_auth_event(
                "register_activation_resend",
                outcome.metric_status(),
                outcome.metric_reason(),
            );
            if let crate::services::auth::local::RegisterActivationResendOutcome::Sent(user) =
                &outcome
            {
                audit::log(
                    state,
                    &request_info.to_context(user.id),
                    audit::AuditAction::UserResendRegistration,
                    audit::AuditEntityType::User,
                    Some(user.id),
                    Some(&user.username),
                    None,
                )
                .await;
            }
        }
        Ok(sends::Sent::PasswordReset(None) | sends::Sent::EmailChange | sends::Sent::Taken) => {}
        Err(error) => {
            tracing::warn!(
                request_id = request.id,
                kind = ?request.kind,
                error = %error,
                "an account mail request failed; it is dropped and its sender may ask again"
            );
            if let Err(error) = auth_mail_request_repo::delete(state.writer_db(), request.id).await
            {
                tracing::warn!(
                    request_id = request.id,
                    error = %error,
                    "dropping a failed account mail request failed; the worker retries it"
                );
            }
        }
    }
}
