//! What Drive's verification links mean on top of Forge's one-time tokens: the purposes, the
//! lifetimes and cooldown periods taken from the runtime policy, the shared account-row lock and
//! the activation link registration sends.

use aster_forge_auth::AuthTxn;
use aster_forge_auth::stage::{Account, AccountHeld, Cooldown, Token};
use aster_forge_auth::verification::{
    CooldownDecision, CooldownPeriod, CooldownSubject, Lifetime, MAX_COOLDOWN_SECS,
    MAX_LIFETIME_SECS, VerificationPurpose, VerificationSubject,
};
use aster_forge_db::lock::Locked;
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::reverse_dns::ReverseDns;

use aster_drive_model::entities::user;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::auth_runtime::RuntimeContactVerificationPolicy;
use crate::config::branding;
use crate::db::repository::user_repo;
use crate::errors::{AsterError, Result, auth_forbidden_with_code};
use crate::runtime::SharedRuntimeState;
use crate::services::mail::{outbox, template::MailTemplatePayload};

/// Account activation after registration. A persistence contract: renaming it orphans every
/// outstanding link.
pub(super) const REGISTER_ACTIVATION: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.register-activation"));
/// Password reset.
pub(super) const PASSWORD_RESET: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.password-reset"));
/// Email change; the token's target is the address the confirmation writes.
pub(super) const CONTACT_CHANGE: VerificationPurpose =
    VerificationPurpose::new(ReverseDns::new("com.astercosm.drive.contact-change"));

/// A link lifetime from a runtime TTL. The runtime settings refuse values outside Forge's range,
/// so the clamp only guards rows stored before that check existed.
pub(super) fn link_lifetime(ttl_secs: u64) -> Result<Lifetime> {
    let secs =
        u32::try_from(ttl_secs.clamp(1, u64::from(MAX_LIFETIME_SECS))).unwrap_or(MAX_LIFETIME_SECS);
    Lifetime::from_secs(secs).map_err(AsterError::from)
}

/// A send cooldown from a runtime interval, clamped like [`link_lifetime`].
pub(super) fn cooldown_period(interval_secs: u64) -> Result<CooldownPeriod> {
    let secs = u32::try_from(interval_secs.clamp(1, u64::from(MAX_COOLDOWN_SECS)))
        .unwrap_or(MAX_COOLDOWN_SECS);
    CooldownPeriod::from_secs(secs).map_err(AsterError::from)
}

/// Locks the user row inside the caller's transaction and requires an active account. A missing
/// and a disabled account answer the same. The witness dates the writes after the lock.
pub(super) async fn lock_active_user<C: InTransaction>(
    txn: &C,
    user_id: i64,
) -> Result<Locked<'_, user::Model>> {
    let disabled =
        || auth_forbidden_with_code(ApiErrorCode::AuthAccountDisabled, "account is disabled");
    match user_repo::lock_by_id(txn, user_id).await {
        Ok(user) if user.status.is_active() => Ok(user),
        Ok(_) | Err(AsterError::RecordNotFound(_)) => Err(disabled()),
        Err(error) => Err(error),
    }
}

/// Issues the activation link of a newly registered account and queues its mail, starting the
/// account's resend cooldown, in one transaction. `account` holds the account's row lock.
pub(crate) async fn issue_activation_link(
    state: &impl SharedRuntimeState,
    account: AuthTxn<'_, Account, AccountHeld>,
    user: &user::Model,
) -> Result<()> {
    let policy = RuntimeContactVerificationPolicy::from_runtime_config(state.runtime_config());
    let subject = VerificationSubject::account_of(&account)?;
    let cooling = account.advance::<Cooldown>();
    // The link is issued either way: registration always mails it. The cooldown started here
    // only limits the first resend.
    match state
        .forge_stores()
        .verification_cooldowns
        .try_start_in(
            &cooling,
            &REGISTER_ACTIVATION,
            &[CooldownSubject::Subject(&subject)],
            cooldown_period(policy.resend_cooldown_secs)?,
        )
        .await?
    {
        CooldownDecision::Started | CooldownDecision::CoolingDown { .. } => {}
    }
    let token = cooling.advance::<Token>();
    let issued = state
        .forge_stores()
        .verification_tokens
        .issue_link_in(
            &token,
            &REGISTER_ACTIVATION,
            &subject,
            Some(&super::link_target(&user.email)?),
            link_lifetime(policy.register_activation_ttl_secs)?,
        )
        .await?;
    outbox::enqueue(
        &state.forge_stores().mail_outbox,
        &token.transaction(),
        &user.email,
        Some(&user.username),
        MailTemplatePayload::register_activation(
            &user.username,
            issued.secret().expose(),
            &branding::title_or_default(state.runtime_config()),
        ),
    )
    .await?;
    Ok(())
}
