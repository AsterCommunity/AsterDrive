//! Drive's hooks for Forge's account flows and external sign-in: the product profile row, the
//! local email policy, mail templates and audit entries, the credential rows a reset removes,
//! and the administrator rule. Shared by the local account flows and the external sign-in; the
//! other issues' gaps are marked with their tracking issue.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::Set;

use aster_drive_model::entities::{account_profile, external_auth_provider};
use aster_drive_model::types::{
    AuditAction, AuditEntityType, AvatarSource, StoredUserConfig, UserRole,
};
use aster_forge_audit::AuditLogCreate;
use aster_forge_auth::accounts::lifecycle::{
    AccountEvent, AdminAction, ExpiredRegistration, Permission, ResetCredentials,
};
use aster_forge_auth::accounts::{Account, AdminActor, DeletedAccount};
use aster_forge_auth::external::sign_in::{ExternalHooks, ProviderPolicy};
use aster_forge_auth::external::store::ProviderId;
use aster_forge_auth::flows::{
    AccountHooks, AdminRequest, AuditedAccount, FlowAudit, FlowMail, LinkPage, PurgeStep,
};
use aster_forge_cache::CacheBackend;
use aster_forge_db::clock::{Clock, WaitBound};
use aster_forge_db::transaction::TransactionRef;
use aster_forge_external_auth::provider::normalize as external_auth_normalize;
use aster_forge_mail::MailOutboxCreate;
use aster_forge_validation::email::NormalizedEmail;

use crate::config::RuntimeConfig;
use crate::config::auth_runtime::{AUTH_EMAIL_CODE_LOGIN_ENABLED, RuntimeAuthPolicy};
use crate::config::branding;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::config::mail::runtime_mail_settings;
use crate::db::repository::{
    account_profile_repo, external_auth_provider_repo, passkey_repo, webdav_account_repo,
};
use crate::errors::{AsterError, Result};
use crate::services::mail::template::MailTemplatePayload;
use crate::services::ops::audit::{self, AuditRequestInfo};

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
    runtime_config: Arc<RuntimeConfig>,
    clock: Clock,
    cache: Arc<dyn CacheBackend>,
}

impl DriveAccountHooks {
    /// The hooks over the process's live configuration and clock.
    #[must_use]
    pub(crate) fn new(
        runtime_config: Arc<RuntimeConfig>,
        clock: Clock,
        cache: Arc<dyn CacheBackend>,
    ) -> Self {
        Self {
            runtime_config,
            clock,
            cache,
        }
    }

    /// Whether the instance takes new accounts at all (the external sign-in reads it).
    pub(crate) fn registration_open(&self) -> bool {
        RuntimeAuthPolicy::from_runtime_config(&self.runtime_config).allow_user_registration
    }

    /// Whether mail delivery is configured; the external provider policy reads it.
    pub(crate) fn mail_configured(&self) -> bool {
        runtime_mail_settings(&self.runtime_config).is_configured()
    }

    /// The external provider row's policy for Forge's external sign-in.
    pub(crate) fn provider_policy(
        &self,
        provider: &external_auth_provider::Model,
    ) -> Result<ProviderPolicy> {
        let allowed_domains =
            external_auth_normalize::parse_allowed_domains(provider.allowed_domains.as_deref())?;
        let account_creation = if provider.auto_provision_enabled {
            aster_forge_auth::external::sign_in::AccountCreation::Immediate
        } else {
            aster_forge_auth::external::sign_in::AccountCreation::AfterMailConfirmation
        };
        Ok(ProviderPolicy {
            enabled: provider.enabled,
            display_name: provider.display_name.clone(),
            kind: provider.provider_kind,
            account_creation,
            registration_open: self.registration_open(),
            allowed_domains: (!allowed_domains.is_empty()).then_some(allowed_domains),
            // Drive's provider table predates these policy columns; until a migration adds
            // them, no domain is authoritative and no Microsoft tenant is trusted.
            authoritative_domains: Vec::new(),
            trusted_tenant: None,
        })
    }

    /// The site's name for a mail, as branded now.
    fn site_name(&self) -> String {
        branding::title_or_default(&self.runtime_config)
    }

    /// The outbox row of `payload` under `template`, with Forge's key, recipient and supersede
    /// rule (Forge sets them anyway).
    fn outbox_row(
        mail: &FlowMail<'_>,
        payload: &MailTemplatePayload,
        recipient_name: Option<&str>,
    ) -> Result<MailOutboxCreate> {
        payload
            .outbox_create(
                mail.idempotency_key().to_string(),
                mail.recipient(),
                recipient_name,
                mail.supersede(),
            )
            .map_err(hook_error)
    }

    /// The link payload of `link` as Drive's template (its full URL for Forge's page), with the
    /// template and the greeting.
    fn link_payload(
        &self,
        link: &aster_forge_auth::flows::LinkMail<'_>,
    ) -> Result<(MailTemplatePayload, Option<String>)> {
        let username = link.account().username();
        let site = self.site_name();
        Ok(match link.flow() {
            aster_forge_auth::flows::MailFlow::Activation => (
                MailTemplatePayload::register_activation(
                    username,
                    &link.url(ACTIVATION_PAGE),
                    &site,
                ),
                Some(username.to_owned()),
            ),
            aster_forge_auth::flows::MailFlow::PasswordReset => (
                MailTemplatePayload::password_reset(
                    username,
                    &link.url(PASSWORD_RESET_PAGE),
                    &site,
                ),
                Some(username.to_owned()),
            ),
            aster_forge_auth::flows::MailFlow::EmailChange => (
                MailTemplatePayload::contact_change_confirmation(
                    username,
                    &link.url(EMAIL_CHANGE_PAGE),
                    &site,
                ),
                Some(username.to_owned()),
            ),
            aster_forge_auth::flows::MailFlow::AddressTaken => {
                // Not admitted (`admits_in`).
                return Err(no_mail("a taken address"));
            }
        })
    }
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
    format_mail_duration((expires_at - now).num_seconds().max(1))
}

/// Formats a whole number of seconds as the mails' human-readable lifetime.
fn format_mail_duration(total_secs: i64) -> String {
    let total_secs = total_secs.max(1);
    let (value, unit) = if total_secs >= 86_400 && total_secs % 86_400 == 0 {
        (total_secs / 86_400, "day")
    } else if total_secs >= 3_600 && total_secs % 3_600 == 0 {
        (total_secs / 3_600, "hour")
    } else if total_secs >= 60 {
        ((total_secs + 59) / 60, "minute")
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
        // Drive records no audit action for these yet; TODO(#880) for the local flows and
        // TODO(#882) for administration once those issues migrate their routes.
        AccountEvent::AddressTakenNoticed
        | AccountEvent::ActivationFailed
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
    type PurgeEffects = ();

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
                LocalEmailPolicy::from_runtime_config(&self.runtime_config)
                    .check_not_blocked(account.email())
                    .is_ok()
            }
            aster_forge_auth::flows::MailFlow::PasswordReset
            | aster_forge_auth::flows::MailFlow::EmailChange => true,
            // TODO(#880): Drive has no taken-address notice template yet; it keeps the old
            // behavior of mailing nothing for a registration with a taken address.
            aster_forge_auth::flows::MailFlow::AddressTaken => false,
        })
    }

    fn flow_mail(
        &self,
        mail: &FlowMail<'_>,
        _profile: Option<&account_profile::Model>,
        _context: &AuditRequestInfo,
    ) -> Result<MailOutboxCreate> {
        match mail {
            FlowMail::Link(link) => {
                let (payload, name) = self.link_payload(link)?;
                Self::outbox_row(mail, &payload, name.as_deref())
            }
            FlowMail::PasswordChanged(notice) => {
                let username = notice.account().username();
                let payload =
                    MailTemplatePayload::password_reset_notice(username, &self.site_name());
                Self::outbox_row(mail, &payload, Some(username))
            }
            FlowMail::EmailChanged(notice) => {
                let username = notice.account().username();
                let payload = MailTemplatePayload::contact_change_notice(
                    username,
                    notice.to(),
                    notice.account().email(),
                    &self.site_name(),
                );
                Self::outbox_row(mail, &payload, Some(username))
            }
            FlowMail::EmailCode(code) => {
                let username = code.account().username();
                let now = self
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
                Self::outbox_row(mail, &payload, Some(username))
            }
            FlowMail::ExternalMailStep(step) => {
                let link = step.url(EXTERNAL_MAIL_STEP_PAGE);
                let now = self
                    .clock
                    .now_unlocked(WaitBound::NoLock)
                    .map_err(hook_error)?;
                let expires_in = format_duration(step.expires_at(), now);
                let payload = MailTemplatePayload::external_auth_email_verification(
                    step.to(),
                    &link,
                    step.provider(),
                    &self.site_name(),
                    &expires_in,
                );
                Self::outbox_row(mail, &payload, None)
            }
            FlowMail::Invitation(invitation) => {
                let lifetime =
                    crate::config::auth_runtime::user_invitation_ttl_secs(&self.runtime_config);
                let expires_in = format_mail_duration(i64::try_from(lifetime).unwrap_or(i64::MAX));
                let payload = MailTemplatePayload::user_invitation(
                    invitation.to(),
                    &invitation.url(INVITATION_PAGE),
                    &self.site_name(),
                    &expires_in,
                );
                Self::outbox_row(mail, &payload, None)
            }
            FlowMail::SignInMethodAdded(notice) => {
                let username = notice.account().username();
                let payload = MailTemplatePayload::external_auth_sign_in_method_added(
                    username,
                    notice.provider(),
                    &self.site_name(),
                );
                Self::outbox_row(mail, &payload, Some(username))
            }
            FlowMail::SecondFactorRemoved(_) => Err(AsterError::internal_error(
                "second-factor removal notice has no Drive mail template yet (TODO(#879))",
            )),
            // Not admitted yet: TODO(#880) covers Drive's taken-address and address-in-use
            // notices.
            FlowMail::AddressTaken(_) | FlowMail::AddressInUse(_) => {
                Err(no_mail("a taken address or address in use"))
            }
        }
    }

    fn flow_audit(
        &self,
        audit_entry: &FlowAudit<'_>,
        context: &AuditRequestInfo,
    ) -> Result<Option<AuditLogCreate>> {
        let event = audit_entry.event();
        let Some((action, entity_type)) = flow_audit_target(event) else {
            return Ok(None);
        };
        if !audit::should_record_with_config(&self.runtime_config, action) {
            return Ok(None);
        }
        let account = audit_entry.account();
        let mut details = serde_json::Map::new();
        details.insert(
            "event".to_string(),
            serde_json::Value::String(event.as_str().to_string()),
        );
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
        Ok(Some(AuditLogCreate {
            idempotency_key: audit_entry.idempotency_key().clone(),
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
            crate::webdav::auth::invalidate_webdav_auth_for_username_cache(&self.cache, &username)
                .await;
        }
        Ok(())
    }

    async fn account_deleted_in(&self, _txn: TransactionRef<'_>, account: &Account) -> Result<()> {
        // TODO(#876): Drive's purge of the account's files, folders, shares and storage rows
        // runs through `purge_deleted_in` once the account purge adoption lands.
        tracing::debug!(
            account_id = account.id().get(),
            "account deletion hook completed; content purge awaits #876"
        );
        Ok(())
    }

    fn purge_effects(&self) {}

    async fn purge_deleted_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &DeletedAccount,
        _effects: &mut (),
    ) -> Result<PurgeStep> {
        // TODO(#876): delete the account's files/folders/shares/profile rows in batches and
        // return `PurgeStep::Done` when nothing is left.
        Ok(PurgeStep::Done)
    }

    async fn admits_new_address_in(
        &self,
        _txn: TransactionRef<'_>,
        _account: &Account,
        address: &NormalizedEmail,
    ) -> Result<bool> {
        // Request paths pre-check the allowlist to keep Drive's stable error codes; every path,
        // including resend and confirmation, re-checks the blocklist here.
        Ok(LocalEmailPolicy::from_runtime_config(&self.runtime_config)
            .check_not_blocked(address.as_str())
            .is_ok())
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
        _txn: TransactionRef<'_>,
        _account: &Account,
    ) -> Result<bool> {
        let values = self.runtime_config.values();
        let enabled = AUTH_EMAIL_CODE_LOGIN_ENABLED
            .read(values.as_ref())
            .map_err(hook_error)?
            .get();
        Ok(enabled && self.mail_configured())
    }

    async fn account_created_in(
        &self,
        txn: TransactionRef<'_>,
        account: &Account,
        display_name: Option<&str>,
        _context: &AuditRequestInfo,
    ) -> Result<()> {
        let policy_group_id =
            crate::services::system_setup::configured_default_policy_group_id(&txn)
                .await
                .unwrap_or(None);
        let storage_quota = self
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
        // Existing Drive rule: the administrator role gates every management request. The
        // initial-account exception is still enforced by the admin routes; TODO(#882) replaces
        // both with the last-active-administrator rule.
        let AdminActor::Account(actor_id) = actor else {
            return Ok(Permission::Allowed);
        };
        let actor_profile = account_profile_repo::find_by_id(&txn, actor_id.get()).await?;
        let actor_is_admin = actor_profile.is_some_and(|profile| profile.role.is_admin());
        if !actor_is_admin {
            return Ok(Permission::Refused);
        }
        let target_id = match request {
            AdminRequest::Change { target, .. } | AdminRequest::Delete { target } => {
                Some(target.id().get())
            }
            AdminRequest::Create { .. }
            | AdminRequest::ReleaseName { .. }
            | AdminRequest::Invite { .. } => None,
        };
        if let Some(target_id) = target_id
            && account_profile_repo::find_by_id(&txn, target_id)
                .await?
                .is_none()
        {
            return Ok(Permission::Refused);
        }
        Ok(Permission::Allowed)
    }

    fn is_retryable(&self, error: &AsterError) -> bool {
        matches!(
            error.database_error_kind(),
            Some(
                aster_forge_db::DatabaseErrorKind::Deadlock
                    | aster_forge_db::DatabaseErrorKind::SerializationFailure
                    | aster_forge_db::DatabaseErrorKind::LockTimeout
            )
        )
    }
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
