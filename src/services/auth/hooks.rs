//! Drive's hooks for Forge's account flows and external sign-in: the product profile row, the
//! local email policy, mail templates and audit entries, the credential rows a reset removes,
//! and the administrator rule. Shared by the local account flows and the external sign-in; the
//! other issues' gaps are marked with their tracking issue.

use std::sync::{Arc, OnceLock, Weak};

use chrono::{DateTime, Utc};
use sea_orm::Set;

use aster_drive_model::entities::{account_profile, external_auth_provider};
use aster_drive_model::types::{
    AuditAction, AuditEntityType, AvatarSource, StoredUserConfig, UserRole,
};
use aster_forge_audit::AuditLogDraft;
use aster_forge_auth::accounts::lifecycle::{
    AccountEvent, AdminAction, AdminChange, ExpiredRegistration, Permission, ResetCredentials,
};
use aster_forge_auth::accounts::{
    Account, AccountStatus, AdminActor, DeletedAccount, EmailStanding,
};
use aster_forge_auth::external::sign_in::{ExternalHooks, MailAvailability, ProviderPolicy};
use aster_forge_auth::external::store::ProviderId;
use aster_forge_auth::flows::{
    AccountHooks, AdminRequest, AuditedAccount, FlowAudit, FlowMail, LinkPage, PurgeStep,
};
use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction::TransactionRef;
use aster_forge_external_auth::provider::normalize as external_auth_normalize;
use aster_forge_mail::MailOutboxDraft;
use aster_forge_validation::email::NormalizedEmail;

use crate::config::auth_runtime::{RuntimeAuthPolicy, RuntimeEmailCodeLoginPolicy};
use crate::config::branding;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::config::mail::runtime_mail_settings;
use crate::db::repository::{
    account_profile_repo, external_auth_provider_repo, passkey_repo, share_repo, user_repo,
    webdav_account_repo,
};
use crate::errors::{AsterError, Result};
use crate::services::auth::account_purge;
use crate::services::auth::account_runtime::{AccountRuntimeEffectState, AccountRuntimeHooks};
use crate::services::auth::admin_rules;
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::files::trash::coordination::PurgeGuard;
use crate::services::mail::template::MailTemplatePayload;
use crate::services::ops::audit::{self, AuditRequestInfo};
use crate::services::workspace::scope::WorkspaceResourceScope;

/// The external sign-in mail step page; the page reads `#token` and `#pending`.
const EXTERNAL_MAIL_STEP_PAGE: LinkPage = LinkPage::new("/login");
/// The local account pages mailed links open; fragments carry the link's secret.
const ACTIVATION_PAGE: LinkPage = LinkPage::new("/login");
const PASSWORD_RESET_PAGE: LinkPage = LinkPage::new("/reset-password");
const EMAIL_CHANGE_PAGE: LinkPage = LinkPage::new("/login");
/// The invitation acceptance page; the mail carries the secret in the fragment
/// (`/invite#token=…`).
const INVITATION_PAGE: LinkPage = LinkPage::new("/invite");

/// Drive's account hooks over its live runtime configuration and process clock.
#[derive(Clone)]
pub struct DriveAccountHooks {
    runtime: Arc<parking_lot::RwLock<Arc<AccountRuntimeHooks>>>,
    kernel: Arc<OnceLock<Weak<crate::services::auth::kernel::AccountKernel>>>,
}

impl DriveAccountHooks {
    /// The hooks over the process's live runtime handles and the weak account
    /// kernel installed by `AccountKernel::connect`.
    #[must_use]
    pub(crate) fn new(
        runtime: Arc<parking_lot::RwLock<Arc<AccountRuntimeHooks>>>,
        kernel: Arc<OnceLock<Weak<crate::services::auth::kernel::AccountKernel>>>,
    ) -> Self {
        Self { runtime, kernel }
    }

    /// The current runtime handles.
    fn runtime(&self) -> Arc<AccountRuntimeHooks> {
        Arc::clone(&self.runtime.read())
    }

    /// The temporary state view for building commit effects of one purge batch.
    #[expect(
        clippy::expect_used,
        reason = "AccountKernel::connect installs the weak self-reference before any account flow runs"
    )]
    fn kernel(&self) -> Arc<crate::services::auth::kernel::AccountKernel> {
        self.kernel
            .get()
            .and_then(Weak::upgrade)
            .expect("account hooks were built without their account kernel")
    }

    /// Whether the instance takes new accounts at all (the external sign-in reads it).
    pub(crate) fn registration_open(&self) -> bool {
        RuntimeAuthPolicy::from_runtime_config(&self.runtime().runtime_config)
            .allow_user_registration
    }

    /// Whether mail delivery is configured; the external provider policy reads it.
    pub(crate) fn mail_configured(&self) -> bool {
        runtime_mail_settings(&self.runtime().runtime_config).is_configured()
    }

    /// The external provider row's policy for Forge's external sign-in.
    pub(crate) fn provider_policy(
        &self,
        provider: &external_auth_provider::Model,
    ) -> Result<ProviderPolicy> {
        let allowed_domains =
            external_auth_normalize::parse_allowed_domains(provider.allowed_domains.as_deref())?;
        let authoritative_domains = external_auth_normalize::parse_allowed_domains(
            provider.authoritative_domains.as_deref(),
        )?;
        let trusted_tenant = provider.trusted_tenant.as_deref().and_then(|tenant| {
            crate::services::auth::external::validate_trusted_tenant(provider, tenant)
                .inspect_err(|error| {
                    tracing::warn!(
                        provider_id = provider.id,
                        %error,
                        "the trusted tenant no longer fits the provider; treated as none"
                    );
                })
                .ok()
        });
        let mail = if self.mail_configured() {
            MailAvailability::Available
        } else {
            MailAvailability::Unavailable
        };
        // Without mail delivery, a provider stored to create accounts after mail confirmation
        // creates them at the first sign-in instead: the confirmation it asks for could never be
        // sent. Forge still refuses an address the provider does not vouch for as
        // `MailUnavailable` before storing a pending sign-in or queueing mail.
        let account_creation = match (provider.auto_provision_enabled, mail) {
            (true, _) | (false, MailAvailability::Unavailable) => {
                aster_forge_auth::external::sign_in::AccountCreation::Immediate
            }
            (false, MailAvailability::Available) => {
                aster_forge_auth::external::sign_in::AccountCreation::AfterMailConfirmation
            }
        };
        Ok(ProviderPolicy {
            enabled: provider.enabled,
            display_name: provider.display_name.clone(),
            kind: provider.provider_kind,
            account_creation,
            registration_open: self.registration_open(),
            mail,
            allowed_domains: (!allowed_domains.is_empty()).then_some(allowed_domains),
            authoritative_domains,
            trusted_tenant,
        })
    }

    /// The site's name for a mail, as branded now.
    fn site_name(&self) -> String {
        branding::title_or_default(&self.runtime().runtime_config)
    }

    /// The outbox draft of `payload` and recipient name; Forge fills the key, recipient address
    /// and supersede rule from the mail flow.
    fn outbox_row(
        payload: &MailTemplatePayload,
        recipient_name: Option<&str>,
    ) -> Result<MailOutboxDraft> {
        payload.outbox_draft(recipient_name).map_err(hook_error)
    }

    /// The link payload of `link` as Drive's template (its full URL for Forge's page).
    fn link_payload(
        &self,
        link: &aster_forge_auth::flows::LinkMail<'_>,
    ) -> Result<MailTemplatePayload> {
        let username = link.account().username();
        let site = self.site_name();
        Ok(match link.flow() {
            aster_forge_auth::flows::MailFlow::Activation => {
                MailTemplatePayload::register_activation(
                    username,
                    &link.url(ACTIVATION_PAGE),
                    &site,
                )
            }
            aster_forge_auth::flows::MailFlow::PasswordReset => {
                MailTemplatePayload::password_reset(username, &link.url(PASSWORD_RESET_PAGE), &site)
            }
            aster_forge_auth::flows::MailFlow::EmailChange => {
                MailTemplatePayload::contact_change_confirmation(
                    username,
                    &link.url(EMAIL_CHANGE_PAGE),
                    &site,
                )
            }
            aster_forge_auth::flows::MailFlow::AddressTaken => {
                // Not admitted (`admits_in`).
                return Err(no_mail("a taken address"));
            }
        })
    }
}

/// The name a mail greets its recipient by and carries in the envelope: the profile's display
/// name when set and not blank, the account's username otherwise.
fn recipient_display_name(profile: Option<&account_profile::Model>, username: &str) -> String {
    profile
        .and_then(|profile| profile.display_name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| username.to_owned(), str::to_owned)
}

/// The error of a mail Drive does not send for this event yet.
fn no_mail(what: &str) -> AsterError {
    AsterError::internal_error(format!("Drive sends no mail for {what}"))
}

fn hook_error(error: impl std::fmt::Display) -> AsterError {
    AsterError::internal_error(format!("auth hook failed: {error}"))
}

/// Formats a remaining lifetime like the existing mail templates expect.
fn format_duration(expires_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    format_mail_duration(expires_at.signed_duration_since(now).num_seconds().max(1))
}

/// Formats a whole number of seconds as the mails' human-readable lifetime.
fn format_mail_duration(total_secs: i64) -> String {
    let total_secs = total_secs.max(1);
    let (value, unit) = if total_secs >= 86_400 && total_secs % 86_400 == 0 {
        (total_secs / 86_400, "day")
    } else if total_secs >= 3_600 && total_secs % 3_600 == 0 {
        (total_secs / 3_600, "hour")
    } else if total_secs >= 60 {
        (total_secs.saturating_add(59) / 60, "minute")
    } else {
        (total_secs, "second")
    };
    let suffix = if value == 1 { "" } else { "s" };
    format!("{value} {unit}{suffix}")
}

/// The audit action and entity type of a flow event; `None` where Drive has no audit action
/// yet (tracked under the flow's issue).
const fn flow_audit_target(event: AccountEvent) -> Option<(AuditAction, AuditEntityType)> {
    Some(match event {
        AccountEvent::ResetMailed => (AuditAction::UserRequestPasswordReset, AuditEntityType::User),
        AccountEvent::ActivationMailed => {
            (AuditAction::UserResendRegistration, AuditEntityType::User)
        }
        AccountEvent::Activated => (AuditAction::UserConfirmRegistration, AuditEntityType::User),
        AccountEvent::PasswordReset => {
            (AuditAction::UserConfirmPasswordReset, AuditEntityType::User)
        }
        AccountEvent::PasswordChanged => (AuditAction::UserChangePassword, AuditEntityType::User),
        AccountEvent::EmailChangeRequested => {
            (AuditAction::UserRequestEmailChange, AuditEntityType::User)
        }
        AccountEvent::EmailChanged | AccountEvent::ProvenByEmailChange => {
            (AuditAction::UserConfirmEmailChange, AuditEntityType::User)
        }
        AccountEvent::CreatedThroughProvider => (
            AuditAction::UserExternalAuthLink,
            AuditEntityType::ExternalAuthIdentity,
        ),
        AccountEvent::ProvenThroughProvider => (
            AuditAction::UserExternalAuthLogin,
            AuditEntityType::ExternalAuthIdentity,
        ),
        AccountEvent::IdentityLinked => (
            AuditAction::UserExternalAuthLink,
            AuditEntityType::ExternalAuthIdentity,
        ),
        AccountEvent::IdentityUnlinked => (
            AuditAction::UserExternalAuthUnlink,
            AuditEntityType::ExternalAuthIdentity,
        ),
        AccountEvent::AddressTakenNoticed => {
            (AuditAction::UserAddressTakenNoticed, AuditEntityType::User)
        }
        AccountEvent::CreatedThroughInvitation => {
            (AuditAction::UserRegister, AuditEntityType::User)
        }
        AccountEvent::EmailCodeSent => (
            AuditAction::UserMfaEmailCodeSend,
            AuditEntityType::MfaFactor,
        ),
        AccountEvent::ProvenByEmailCode => {
            (AuditAction::UserConfirmEmailChange, AuditEntityType::User)
        }
        AccountEvent::Administered(AdminAction::Invite)
        | AccountEvent::AdministrationRefused(AdminAction::Invite) => (
            AuditAction::AdminCreateInvitation,
            AuditEntityType::Invitation,
        ),
        AccountEvent::Administered(action) => (administered_action(action), AuditEntityType::User),
        AccountEvent::AdministrationRefused(action) => {
            (administered_action(action), AuditEntityType::User)
        }
        // Drive records no audit action for these events yet.
        AccountEvent::ActivationFailed
        | AccountEvent::ActivationRefused
        | AccountEvent::CredentialsRemoved
        | AccountEvent::ResetRefused
        | AccountEvent::AccessReviewFinished
        | AccountEvent::EmailChangeCancelled
        | AccountEvent::EmailChangeRefused => return None,
    })
}

/// The Drive audit action of an administrator's Forge change.
const fn administered_action(action: AdminAction) -> AuditAction {
    match action {
        AdminAction::Create => AuditAction::AdminCreateUser,
        AdminAction::Delete => AuditAction::AdminForceDeleteUser,
        AdminAction::EndSessions => AuditAction::AdminRevokeUserSessions,
        AdminAction::TemporaryPassword => AuditAction::AdminResetUserPassword,
        AdminAction::RemoveSecondFactor => AuditAction::AdminResetUserMfa,
        AdminAction::Invite => AuditAction::AdminCreateInvitation,
        AdminAction::RequirePasswordChange
        | AdminAction::WaivePasswordChange
        | AdminAction::Enable
        | AdminAction::Disable
        | AdminAction::Activate
        | AdminAction::Prove
        | AdminAction::Unprove
        | AdminAction::Rename
        | AdminAction::Email
        | AdminAction::ReleaseName => AuditAction::AdminUpdateUser,
    }
}

/// The audited account's name, live or deleted.
fn audited_name(account: AuditedAccount<'_>) -> String {
    match account {
        AuditedAccount::Live(account) => account.username().to_owned(),
        AuditedAccount::Deleted(account) => account.username().to_owned(),
        AuditedAccount::NotCreated(new) => new.username.as_str().to_owned(),
        AuditedAccount::NotInvited(email) => email.as_str().to_owned(),
    }
}

impl AccountHooks for DriveAccountHooks {
    type Error = AsterError;
    type Profile = account_profile::Model;
    type Context = AuditRequestInfo;
    type PurgeEffects = StorageCommitEffects;

    async fn lock_profile_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<Option<account_profile::Model>> {
        account_profile_repo::lock_by_id(&txn, account.id().get()).await
    }

    async fn admits_in(
        &self,
        _txn: TransactionRef<'_>,
        account: &Account,
        _profile: &account_profile::Model,
        flow: aster_forge_auth::flows::MailFlow,
    ) -> Result<bool> {
        Ok(match flow {
            // Registration pre-checks the full local policy; delivery (including an activation
            // resend) re-checks only the blocklist, so an allowlist edit never suppresses a
            // pending account's mail.
            aster_forge_auth::flows::MailFlow::Activation => {
                LocalEmailPolicy::from_runtime_config(&self.runtime().runtime_config)
                    .check_not_blocked(account.email())
                    .is_ok()
            }
            aster_forge_auth::flows::MailFlow::PasswordReset
            | aster_forge_auth::flows::MailFlow::EmailChange => true,
            // The address owner should know someone tried to register with it; a blocklist
            // change after the request still suppresses the notice, like an activation mail.
            aster_forge_auth::flows::MailFlow::AddressTaken => {
                LocalEmailPolicy::from_runtime_config(&self.runtime().runtime_config)
                    .check_not_blocked(account.email())
                    .is_ok()
            }
        })
    }

    async fn has_passkey(&self, account: &Account) -> Result<bool> {
        let runtime = self.runtime();
        passkey_repo::exists_for_user(&runtime.writer, account.id().get()).await
    }

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        profile: Option<&account_profile::Model>,
        _context: &AuditRequestInfo,
    ) -> Result<MailOutboxDraft> {
        match mail {
            FlowMail::Link(link) => {
                let payload = self.link_payload(link)?;
                let display_name = recipient_display_name(profile, link.account().username());
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::PasswordChanged(notice) => {
                let username = notice.account().username();
                let display_name = recipient_display_name(profile, username);
                let payload =
                    MailTemplatePayload::password_reset_notice(username, &self.site_name());
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::EmailChanged(notice) => {
                let username = notice.account().username();
                let display_name = recipient_display_name(profile, username);
                let payload = MailTemplatePayload::contact_change_notice(
                    username,
                    notice.to(),
                    notice.account().email(),
                    &self.site_name(),
                );
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::EmailCode(code) => {
                let username = code.account().username();
                let display_name = recipient_display_name(profile, username);
                let now = self
                    .runtime()
                    .clock
                    .now_unlocked(WaitBound::NoLock)
                    .map_err(hook_error)?;
                let expires_in = format_duration(code.expires_at(), now);
                let payload = MailTemplatePayload::login_email_code(
                    username,
                    code.code(),
                    &self.site_name(),
                    &expires_in,
                );
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::ExternalMailStep(step) => {
                let link = step.url(EXTERNAL_MAIL_STEP_PAGE);
                let now = self
                    .runtime()
                    .clock
                    .now_unlocked(WaitBound::NoLock)
                    .map_err(hook_error)?;
                let expires_in = format_duration(step.expires_at(), now);
                let payload = MailTemplatePayload::external_auth_email_verification(
                    step.to(),
                    &link,
                    step.provider(),
                    step.external_account(),
                    &self.site_name(),
                    &expires_in,
                );
                Self::outbox_row(&payload, None)
            }
            FlowMail::Invitation(invitation) => {
                let runtime = self.runtime();
                let lifetime =
                    crate::config::auth_runtime::user_invitation_ttl_secs(&runtime.runtime_config);
                let expires_in = format_mail_duration(i64::try_from(lifetime).unwrap_or(i64::MAX));
                let payload = MailTemplatePayload::user_invitation(
                    invitation.to(),
                    &invitation.url(INVITATION_PAGE),
                    &self.site_name(),
                    &expires_in,
                );
                Self::outbox_row(&payload, None)
            }
            FlowMail::SignInMethodAdded(notice) => {
                let username = notice.account().username();
                let display_name = recipient_display_name(profile, username);
                let payload = MailTemplatePayload::external_auth_sign_in_method_added(
                    username,
                    notice.provider(),
                    notice.external_account(),
                    &self.site_name(),
                );
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::SecondFactorRemoved(notice) => {
                let username = notice.account().username();
                let display_name = recipient_display_name(profile, username);
                let payload =
                    MailTemplatePayload::second_factor_removed(username, &self.site_name());
                Self::outbox_row(&payload, Some(&display_name))
            }
            FlowMail::AddressTaken(notice) => {
                let username = notice.account().username();
                let display_name = recipient_display_name(profile, username);
                let payload = MailTemplatePayload::address_taken(username, &self.site_name());
                Self::outbox_row(&payload, Some(&display_name))
            }
            // The notice to the owner of the address an email change asked for: it names neither
            // account, so the requester learns nothing from it.
            FlowMail::AddressInUse(_) => {
                let payload = MailTemplatePayload::email_address_in_use(&self.site_name());
                Self::outbox_row(&payload, None)
            }
        }
    }

    fn flow_audit(
        &self,
        audit_entry: &FlowAudit<'_>,
        context: &AuditRequestInfo,
    ) -> Result<Option<AuditLogDraft>> {
        let event = audit_entry.event();
        // Drive writes the creation's product snapshot (role, quota, policy group, generated
        // password flag) itself in `create_with_audit` and the MFA reset's factor counts itself
        // in `reset_user_mfa`; the flow audit cannot see those fields.
        if matches!(
            event,
            AccountEvent::Administered(AdminAction::Create | AdminAction::RemoveSecondFactor)
        ) {
            return Ok(None);
        }
        let Some((action, entity_type)) = flow_audit_target(event) else {
            return Ok(None);
        };
        if !audit::should_record_with_config(&self.runtime().runtime_config, action) {
            return Ok(None);
        }
        let account = audit_entry.account();
        let mut details = serde_json::Map::new();
        details.insert(
            "event".to_string(),
            serde_json::Value::String(event.as_str().to_string()),
        );
        if matches!(
            event,
            AccountEvent::Administered(_) | AccountEvent::AdministrationRefused(_)
        ) && let AuditedAccount::Live(account) = account
        {
            details.insert(
                "email".to_string(),
                serde_json::Value::String(account.email().to_owned()),
            );
            details.insert(
                "email_verified".to_string(),
                serde_json::Value::Bool(matches!(
                    account.standing(),
                    EmailStanding::Proven { .. } | EmailStanding::Assumed
                )),
            );
            details.insert(
                "status".to_string(),
                serde_json::Value::String(account.status().as_str().to_owned()),
            );
            details.insert(
                "must_change_password".to_string(),
                serde_json::Value::Bool(account.must_change_password()),
            );
        }
        if let Some(identity) = audit_entry.identity() {
            details.insert(
                "provider".to_string(),
                serde_json::Value::from(identity.provider().get()),
            );
            details.insert(
                "issuer".to_string(),
                serde_json::Value::String(identity.namespace().to_string()),
            );
            details.insert(
                "subject".to_string(),
                serde_json::Value::String(identity.subject().to_string()),
            );
        }
        if audit_entry.is_repeat() {
            details.insert("repeat".to_string(), serde_json::Value::Bool(true));
        }
        Ok(Some(AuditLogDraft {
            user_id: audit_entry
                .actor()
                .or_else(|| account.id())
                .map_or(0, |id| id.get()),
            action: action.as_str().to_string(),
            entity_type: entity_type.as_str().to_string(),
            entity_id: account.id().map(|id| id.get()),
            entity_name: Some(audited_name(account)),
            details: Some(serde_json::Value::Object(details).to_string()),
            ip_address: context.ip_address.clone(),
            user_agent: context.user_agent.clone(),
        }))
    }

    async fn remove_unactivated_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<ExpiredRegistration> {
        account_profile_repo::delete_by_id(&txn, account.id().get()).await?;
        Ok(ExpiredRegistration::Remove)
    }

    async fn remove_credentials_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<()> {
        // Passkeys and WebDAV passwords sign in without a local password; the reset's version
        // bump ends every session, and these rows go with it.
        passkey_repo::delete_all_for_user_in(&txn, account.id().get()).await?;
        let usernames = webdav_account_repo::find_all_by_user(&txn, account.id().get())
            .await?
            .into_iter()
            .map(|row| row.username)
            .collect::<Vec<_>>();
        webdav_account_repo::delete_all_by_user(&txn, account.id().get()).await?;
        for username in usernames {
            crate::webdav::auth::invalidate_webdav_auth_for_username_cache(
                &self.runtime().cache,
                &username,
            )
            .await;
        }
        Ok(())
    }

    async fn account_deleted_in(&self, txn: TransactionRef<'_>, account: &Account) -> Result<()> {
        let account_id = account.id().get();
        let scope = WorkspaceResourceScope::Personal {
            user_id: account_id,
        };
        let runtime = self.runtime();
        PurgeGuard::Mutation
            .enforce_on(&txn, scope, &runtime.task_queue)
            .await?;
        user_repo::lock_profile_by_id(&txn, account_id).await?;
        let removed_shares = share_repo::delete_all_by_user(&txn, account_id).await?;
        tracing::debug!(
            account_id,
            removed_shares,
            "account deletion closed the account's public shares"
        );
        Ok(())
    }

    fn purge_effects(&self) -> StorageCommitEffects {
        let runtime = self.runtime();
        let state = AccountRuntimeEffectState::new(&runtime, self.kernel());
        StorageCommitEffects::new(&state)
    }

    async fn purge_deleted_in(
        &self,
        txn: TransactionRef<'_>,
        account: &DeletedAccount,
        effects: &mut Self::PurgeEffects,
    ) -> Result<PurgeStep> {
        let runtime = self.runtime();
        account_purge::purge_deleted_in(txn, &runtime.task_queue, account, effects).await
    }

    async fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        address: &NormalizedEmail,
    ) -> Result<bool> {
        // Request paths pre-check the allowlist to keep Drive's stable error codes; every path,
        // including resend and confirmation, re-checks the blocklist here.
        Ok(
            LocalEmailPolicy::from_runtime_config(&self.runtime().runtime_config)
                .check_not_blocked(address.as_str())
                .is_ok(),
        )
    }

    async fn account_recovered_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        _credentials: ResetCredentials,
    ) -> Result<()> {
        // Forge clears the pending address and every link; Drive keeps no other pending
        // account change of its own.
        Ok(())
    }

    async fn email_code_factor_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
    ) -> Result<bool> {
        let runtime = self.runtime();
        let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(&runtime.runtime_config);
        if !policy.enabled || !self.mail_configured() {
            return Ok(false);
        }
        if policy.allow_totp_fallback {
            return Ok(true);
        }
        crate::services::auth::mfa::totp_enabled_in(&txn, account.id().get())
            .await
            .map(|enabled| !enabled)
    }

    async fn account_created_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        display_name: Option<&str>,
        _context: &AuditRequestInfo,
    ) -> Result<()> {
        crate::services::system_setup::require_ready(&txn).await?;
        let policy_group_id =
            crate::services::system_setup::configured_default_policy_group_id(&txn)
                .await
                .unwrap_or(None);
        let storage_quota = self
            .runtime()
            .runtime_config
            .get_i64("default_storage_quota")
            .unwrap_or(0);
        let now = account.created_at();
        account_profile_repo::create(
            &txn,
            account_profile::ActiveModel {
                id: Set(account.id().get()),
                role: Set(UserRole::User),
                storage_used: Set(0),
                storage_quota: Set(storage_quota),
                policy_group_id: Set(policy_group_id),
                created_at: Set(now),
                updated_at: Set(now),
                config: Set(Option::<StoredUserConfig>::None),
                display_name: Set(display_name
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)),
                wopi_user_info: Set(None),
                avatar_source: Set(AvatarSource::None),
                avatar_key: Set(None),
                avatar_version: Set(0),
            },
        )
        .await?;
        Ok(())
    }

    async fn may_administer_in(
        &self,
        txn: TransactionRef<'_>,
        actor: AdminActor,
        request: AdminRequest<'_>,
    ) -> Result<Permission> {
        let target_id = match request {
            AdminRequest::Change { target, .. } | AdminRequest::Delete { target } => {
                Some(target.id())
            }
            AdminRequest::Create { .. }
            | AdminRequest::ReleaseName { .. }
            | AdminRequest::Invite { .. } => None,
        };
        let mut lock_ids: Vec<i64> = Vec::new();
        if let AdminActor::Account(actor_id) = actor {
            lock_ids.push(actor_id.get());
        }
        if let Some(target_id) = target_id {
            lock_ids.push(target_id.get());
        }
        lock_ids.sort_unstable();
        lock_ids.dedup();
        let mut actor_is_admin = matches!(actor, AdminActor::Offline);
        let mut target_role = None;
        for id in lock_ids {
            let Some(profile) = account_profile_repo::lock_by_id(&txn, id).await? else {
                return Ok(Permission::Refused);
            };
            if let AdminActor::Account(actor_id) = actor
                && actor_id.get() == id
            {
                actor_is_admin = profile.role.is_admin();
            }
            if target_id.is_some_and(|target| target.get() == id) {
                target_role = Some(profile.role);
            }
        }
        if !actor_is_admin {
            return Ok(Permission::Refused);
        }
        match request {
            AdminRequest::Change { target, change } => {
                let Some(role) = target_role else {
                    return Ok(Permission::Refused);
                };
                if matches!(*change, AdminChange::Unprove)
                    && !matches!(target.standing(), EmailStanding::Proven { .. })
                {
                    return Ok(Permission::Refused);
                }
                let disables_admin =
                    matches!(*change, AdminChange::Status(AccountStatus::Disabled))
                        && admin_rules::is_active_administrator(target, role);
                if disables_admin
                    && admin_rules::lock_and_count_active_administrators(
                        &txn,
                        &self.runtime().system_config,
                    )
                    .await?
                        <= 1
                {
                    return Ok(Permission::Refused);
                }
                Ok(Permission::Allowed)
            }
            AdminRequest::Delete { target } => {
                let Some(role) = target_role else {
                    return Ok(Permission::Refused);
                };
                if admin_rules::is_active_administrator(target, role)
                    && admin_rules::lock_and_count_active_administrators(
                        &txn,
                        &self.runtime().system_config,
                    )
                    .await?
                        <= 1
                {
                    return Ok(Permission::Refused);
                }
                Ok(Permission::Allowed)
            }
            AdminRequest::Create { .. }
            | AdminRequest::ReleaseName { .. }
            | AdminRequest::Invite { .. } => Ok(Permission::Allowed),
        }
    }

    fn is_retryable(&self, error: &AsterError) -> bool {
        is_retryable_hook_error(error)
    }
}

/// Whether retrying the Forge transaction may cure `error`: transient locking
/// conflicts and lost connections.
fn is_retryable_hook_error(error: &AsterError) -> bool {
    matches!(error, AsterError::DatabaseConnection(_))
        || matches!(
            error.database_error_kind(),
            Some(
                aster_forge_db::DatabaseErrorKind::Deadlock
                    | aster_forge_db::DatabaseErrorKind::SerializationFailure
                    | aster_forge_db::DatabaseErrorKind::LockTimeout
                    | aster_forge_db::DatabaseErrorKind::ConnectionLost
            )
        )
}

impl ExternalHooks for DriveAccountHooks {
    async fn lock_provider_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<Option<ProviderPolicy>> {
        let row = external_auth_provider_repo::lock_shared_by_id(&txn, provider.get()).await?;
        row.as_ref()
            .map(|row| self.provider_policy(row))
            .transpose()
    }

    async fn delete_provider_row_in(
        &self,
        txn: TransactionRef<'_>,
        provider: ProviderId,
    ) -> Result<bool> {
        external_auth_provider_repo::delete_in_txn(&txn, provider.get()).await
    }
}

#[cfg(test)]
mod tests {
    use super::{is_retryable_hook_error, recipient_display_name};
    use crate::errors::AsterError;
    use aster_drive_model::entities::account_profile;
    use aster_drive_model::types::{AvatarSource, UserRole};
    use aster_forge_db::{DatabaseErrorKind, DbError};

    fn profile_with_name(display_name: Option<&str>) -> account_profile::Model {
        let now = crate::test_support::test_now();
        account_profile::Model {
            id: 1,
            role: UserRole::User,
            storage_used: 0,
            storage_quota: 0,
            policy_group_id: None,
            display_name: display_name.map(str::to_owned),
            wopi_user_info: None,
            avatar_source: AvatarSource::None,
            avatar_key: None,
            avatar_version: 0,
            created_at: now,
            updated_at: now,
            config: None,
        }
    }

    #[test]
    fn recipient_display_name_prefers_a_set_profile_display_name() {
        assert_eq!(
            recipient_display_name(Some(&profile_with_name(Some("  Alice "))), "alice"),
            "Alice"
        );
        assert_eq!(recipient_display_name(None, "alice"), "alice");
        assert_eq!(
            recipient_display_name(Some(&profile_with_name(None)), "alice"),
            "alice"
        );
        assert_eq!(
            recipient_display_name(Some(&profile_with_name(Some("   "))), "alice"),
            "alice"
        );
    }

    #[test]
    fn purge_retryability_includes_lost_connections_and_busy_locks_only() {
        let lost = AsterError::from(DbError::Inferred {
            kind: DatabaseErrorKind::ConnectionLost,
            what: "connection lost",
        });
        assert!(is_retryable_hook_error(&lost));
        assert!(is_retryable_hook_error(&AsterError::database_connection(
            "down"
        )));
        let locked = AsterError::from(DbError::Inferred {
            kind: DatabaseErrorKind::LockTimeout,
            what: "lock timeout",
        });
        assert!(is_retryable_hook_error(&locked));
        let integrity = AsterError::from(DbError::Inferred {
            kind: DatabaseErrorKind::IntegrityConstraint,
            what: "constraint failed",
        });
        assert!(!is_retryable_hook_error(&integrity));
        assert!(!is_retryable_hook_error(&AsterError::validation_error(
            "no"
        )));
    }
}
