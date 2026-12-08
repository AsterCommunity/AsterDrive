//! The worker side of account mail: one recorded request, resolved against the locked account
//! row and sent (or skipped) in the transaction that deletes it.

use aster_forge_auth::stage::{Cooldown, Token};
use aster_forge_auth::verification::{CooldownDecision, CooldownSubject, VerificationSubject};
use aster_forge_auth::{AccountId, with_auth_transaction};
use aster_forge_validation::email::NormalizedEmail;

use aster_drive_model::entities::auth_mail_request;
use aster_drive_model::types::AuthMailRequestKind;

use super::link_target;
use super::links::{
    CONTACT_CHANGE, PASSWORD_RESET, REGISTER_ACTIVATION, cooldown_period, link_lifetime,
};
use crate::config::auth_runtime::RuntimeContactVerificationPolicy;
use crate::config::branding;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::db::repository::{auth_mail_request_repo, user_repo};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::auth::local::shared::find_user_by_identifier;
use crate::services::auth::local::{
    RegisterActivationResendOutcome, UserAuditInfo, is_email_verified,
};
use crate::services::mail::{outbox, template::MailTemplatePayload};

/// What processing one request did.
pub(super) enum Sent {
    /// Another worker took the request first.
    Taken,
    /// A password reset: the eligible account (mailed, or cooling down) to audit, if any.
    PasswordReset(Option<UserAuditInfo>),
    /// An activation resend and its outcome, for the metric and the audit entry.
    ActivationResend(RegisterActivationResendOutcome),
    /// An email change: a link, a notice or nothing was sent.
    EmailChange,
}

/// Processes `request` in one transaction that deletes it first.
pub(super) async fn send(
    state: &impl SharedRuntimeState,
    request: &auth_mail_request::Model,
) -> Result<Sent> {
    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let site_name = branding::title_or_default(state.runtime_config());
    let stores = state.forge_stores();
    with_auth_transaction(state.writer_db(), async |auth| -> Result<Sent> {
        let txn = auth.transaction();
        if !auth_mail_request_repo::delete(&txn, request.id).await? {
            return Ok(Sent::Taken);
        }
        match request.kind {
            AuthMailRequestKind::PasswordReset => {
                let Ok(address) = NormalizedEmail::parse(&request.address) else {
                    return Ok(Sent::PasswordReset(None));
                };
                let Some(candidate) = user_repo::find_by_email(&txn, address.as_str()).await?
                else {
                    return Ok(Sent::PasswordReset(None));
                };
                aster_forge_db::pause_point!("auth_mail.password_reset.found");
                // Eligibility and the cooldown are decided on the locked row, so a concurrent
                // email change cannot redirect the link to an address the account no longer
                // owns.
                let user = user_repo::lock_by_id(&txn, candidate.id).await?;
                if !user.status.is_active()
                    || !is_email_verified(&user)
                    || user.email != address.as_str()
                {
                    return Ok(Sent::PasswordReset(None));
                }
                let account = auth.account_locked(AccountId::new(user.id));
                let subject = VerificationSubject::account_of(&account)?;
                let cooling = account.advance::<Cooldown>();
                let audited = Some(UserAuditInfo {
                    id: user.id,
                    username: user.username.clone(),
                });
                if let CooldownDecision::CoolingDown { .. } = stores
                    .verification_cooldowns
                    .try_start_in(
                        &cooling,
                        &PASSWORD_RESET,
                        &[
                            CooldownSubject::Subject(&subject),
                            CooldownSubject::Address(&address),
                        ],
                        cooldown_period(policy.password_reset_request_cooldown_secs)?,
                    )
                    .await?
                {
                    return Ok(Sent::PasswordReset(audited));
                }
                let token = cooling.advance::<Token>();
                let issued = stores
                    .verification_tokens
                    .issue_link_in(
                        &token,
                        &PASSWORD_RESET,
                        &subject,
                        Some(&link_target(&user.email)?),
                        link_lifetime(policy.password_reset_ttl_secs)?,
                    )
                    .await?;
                outbox::enqueue(
                    &stores.mail_outbox,
                    &token.transaction(),
                    &user.email,
                    Some(&user.username),
                    MailTemplatePayload::password_reset(
                        &user.username,
                        issued.secret().expose(),
                        &site_name,
                    ),
                )
                .await?;
                Ok(Sent::PasswordReset(audited))
            }
            AuthMailRequestKind::ActivationResend => {
                let Some(candidate) = find_user_by_identifier(&txn, &request.address).await? else {
                    return Ok(Sent::ActivationResend(
                        RegisterActivationResendOutcome::EmailNotFound,
                    ));
                };
                let user = user_repo::lock_by_id(&txn, candidate.id).await?.into_row();
                if !user.status.is_active() {
                    return Ok(Sent::ActivationResend(
                        RegisterActivationResendOutcome::AccountDisabled,
                    ));
                }
                if is_email_verified(&user) {
                    return Ok(Sent::ActivationResend(
                        RegisterActivationResendOutcome::AlreadyActive,
                    ));
                }
                if LocalEmailPolicy::from_runtime_config(state.runtime_config())
                    .check_not_blocked(&user.email)
                    .is_err()
                {
                    return Ok(Sent::ActivationResend(
                        RegisterActivationResendOutcome::EmailPolicyRejected,
                    ));
                }
                let account = auth.account_locked(AccountId::new(user.id));
                let subject = VerificationSubject::account_of(&account)?;
                let cooling = account.advance::<Cooldown>();
                if let CooldownDecision::CoolingDown { .. } = stores
                    .verification_cooldowns
                    .try_start_in(
                        &cooling,
                        &REGISTER_ACTIVATION,
                        &[CooldownSubject::Subject(&subject)],
                        cooldown_period(policy.resend_cooldown_secs)?,
                    )
                    .await?
                {
                    return Ok(Sent::ActivationResend(
                        RegisterActivationResendOutcome::Cooldown,
                    ));
                }
                let token = cooling.advance::<Token>();
                let issued = stores
                    .verification_tokens
                    .issue_link_in(
                        &token,
                        &REGISTER_ACTIVATION,
                        &subject,
                        Some(&link_target(&user.email)?),
                        link_lifetime(policy.register_activation_ttl_secs)?,
                    )
                    .await?;
                outbox::enqueue(
                    &stores.mail_outbox,
                    &token.transaction(),
                    &user.email,
                    Some(&user.username),
                    MailTemplatePayload::register_activation(
                        &user.username,
                        issued.secret().expose(),
                        &site_name,
                    ),
                )
                .await?;
                Ok(Sent::ActivationResend(
                    RegisterActivationResendOutcome::Sent(UserAuditInfo {
                        id: user.id,
                        username: user.username,
                    }),
                ))
            }
            AuthMailRequestKind::EmailChange => {
                let (Some(user_id), Ok(address)) =
                    (request.user_id, NormalizedEmail::parse(&request.address))
                else {
                    return Ok(Sent::EmailChange);
                };
                let user = match user_repo::lock_by_id(&txn, user_id).await {
                    Ok(user) => user,
                    Err(crate::errors::AsterError::RecordNotFound(_)) => {
                        return Ok(Sent::EmailChange);
                    }
                    Err(error) => return Err(error),
                };
                // A newer request, a confirmation or a disabled account supersedes this one.
                if !user.status.is_active()
                    || !is_email_verified(&user)
                    || user.pending_email.as_deref() != Some(address.as_str())
                    || user.email == address.as_str()
                {
                    return Ok(Sent::EmailChange);
                }
                let owned_elsewhere = user_repo::find_by_email(&txn, address.as_str())
                    .await?
                    .is_some_and(|owner| owner.id != user.id);
                let account = auth.account_locked(AccountId::new(user.id));
                let subject = VerificationSubject::account_of(&account)?;
                let cooling = account.advance::<Cooldown>();
                let address_ready = matches!(
                    stores
                        .verification_cooldowns
                        .try_start_in(
                            &cooling,
                            &CONTACT_CHANGE,
                            &[CooldownSubject::Address(&address)],
                            cooldown_period(policy.resend_cooldown_secs)?,
                        )
                        .await?,
                    CooldownDecision::Started
                );
                let token = cooling.advance::<Token>();
                if owned_elsewhere {
                    // No link could ever confirm the address: the account's earlier change link
                    // is revoked, and the address learns someone tried to use it.
                    stores
                        .verification_tokens
                        .revoke_in(&token, &CONTACT_CHANGE, &subject)
                        .await?;
                    if address_ready {
                        outbox::enqueue(
                            &stores.mail_outbox,
                            &token.transaction(),
                            address.as_str(),
                            None,
                            MailTemplatePayload::contact_change_address_in_use(
                                address.as_str(),
                                &site_name,
                            ),
                        )
                        .await?;
                    }
                } else {
                    let issued = stores
                        .verification_tokens
                        .issue_link_in(
                            &token,
                            &CONTACT_CHANGE,
                            &subject,
                            Some(&link_target(address.as_str())?),
                            link_lifetime(policy.contact_change_ttl_secs)?,
                        )
                        .await?;
                    if address_ready {
                        outbox::enqueue(
                            &stores.mail_outbox,
                            &token.transaction(),
                            address.as_str(),
                            Some(&user.username),
                            MailTemplatePayload::contact_change_confirmation(
                                &user.username,
                                issued.secret().expose(),
                                &site_name,
                            ),
                        )
                        .await?;
                    }
                }
                Ok(Sent::EmailChange)
            }
        }
    })
    .await
}
