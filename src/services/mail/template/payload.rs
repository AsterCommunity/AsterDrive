//! Mail template payload types and their outbox serialization.

use serde::{Deserialize, Serialize};

use aster_forge_mail::{MailOutboxDraft, MailTemplateCode, StoredMailPayload};

use super::{
    MailTemplate, Result, default_external_auth_expires_in, default_external_auth_provider_name,
    default_login_email_code_expires_in, default_mail_template_lang, default_site_name,
    default_user_invitation_expires_in, deserialize_payload, serialize_payload,
};

/// Template variables for the register activation mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterActivationPayload {
    /// Display name of the account awaiting activation.
    pub username: String,
    /// Activation token embedded in the verification URL.
    pub token: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the contact-change confirmation mail sent to the new address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactChangeConfirmationPayload {
    /// Display name of the user changing their contact address.
    pub username: String,
    /// Confirmation token embedded in the verification URL.
    pub token: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the password reset request mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordResetPayload {
    /// Display name of the user who requested the reset.
    pub username: String,
    /// Reset token embedded in the reset URL.
    pub token: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the notice sent after a password reset succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordResetNoticePayload {
    /// Display name of the user whose password was changed.
    pub username: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the notice that an administrator removed the account's second factors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondFactorRemovedPayload {
    /// Display name of the account whose second factors were removed.
    pub username: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the notice sent to the owner of an address someone tried to register
/// with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressTakenPayload {
    /// Display name of the account that owns the address.
    pub username: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the notice sent to the owner of an address someone tried to change an
/// account's address to; it names no account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailAddressInUsePayload {
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the contact-change notice sent to the previous address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactChangeNoticePayload {
    /// Display name of the user who changed their contact address.
    pub username: String,
    /// Address the mail is sent to, now replaced by the new address.
    pub previous_email: String,
    /// Address that became active after the confirmation.
    pub new_email: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the external-auth email verification mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAuthEmailVerificationPayload {
    /// Address being verified for the pending external-auth login.
    pub email: String,
    /// Verification token embedded in the verification URL.
    pub token: String,
    /// Display name of the external auth provider, e.g. an OIDC issuer.
    #[serde(default = "default_external_auth_provider_name")]
    pub provider_name: String,
    /// The external account (its login, or its id at the provider).
    #[serde(default)]
    pub external_account: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
    /// Human-readable validity window of the link, e.g. `"30 minutes"`.
    #[serde(default = "default_external_auth_expires_in")]
    pub expires_in: String,
}

/// Template variables for the notice that a new external sign-in method was linked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAuthSignInMethodAddedPayload {
    /// Display name of the account that gained the sign-in method.
    pub username: String,
    /// Display name of the external auth provider, e.g. an OIDC issuer.
    #[serde(default = "default_external_auth_provider_name")]
    pub provider_name: String,
    /// The external account (its login, or its id at the provider).
    #[serde(default)]
    pub external_account: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
}

/// Template variables for the one-time login code mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginEmailCodePayload {
    /// Display name of the user requesting the login code.
    pub username: String,
    /// One-time login code the recipient must enter to finish signing in.
    pub code: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
    /// Human-readable validity window of the code, e.g. `"10 minutes"`.
    #[serde(default = "default_login_email_code_expires_in")]
    pub expires_in: String,
    /// BCP 47 language tag for the HTML mail, e.g. `"en"`; falls back to
    /// `"en"` when missing or not alphanumeric-dash.
    #[serde(default = "default_mail_template_lang")]
    pub lang: String,
}

/// Template variables for the user invitation mail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInvitationPayload {
    /// Address the invitation is sent to.
    pub email: String,
    /// Pre-authorized URL the invitee opens to accept the invitation.
    pub invitation_url: String,
    /// Branding title shown in the mail body, defaulted for old stored rows.
    #[serde(default = "default_site_name")]
    pub site_name: String,
    /// Human-readable validity window of the invitation, e.g. `"72 hours"`.
    #[serde(default = "default_user_invitation_expires_in")]
    pub expires_in: String,
}

/// Typed payload for one of the built-in mail templates, stored as JSON in
/// the outbox and turned into placeholder sets at delivery time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailTemplatePayload {
    /// Payload for the register activation mail.
    RegisterActivation(RegisterActivationPayload),
    /// Payload for the contact-change confirmation mail.
    ContactChangeConfirmation(ContactChangeConfirmationPayload),
    /// Payload for the password reset mail.
    PasswordReset(PasswordResetPayload),
    /// Payload for the post-reset security notice mail.
    PasswordResetNotice(PasswordResetNoticePayload),
    /// Payload for the second-factor removal notice mail.
    SecondFactorRemoved(SecondFactorRemovedPayload),
    /// Payload for the taken-address notice mail.
    AddressTaken(AddressTakenPayload),
    /// Payload for the address-in-use notice mail.
    EmailAddressInUse(EmailAddressInUsePayload),
    /// Payload for the contact-change notice mail.
    ContactChangeNotice(ContactChangeNoticePayload),
    /// Payload for the external-auth email verification mail.
    ExternalAuthEmailVerification(ExternalAuthEmailVerificationPayload),
    /// Payload for the new external sign-in method notice mail.
    ExternalAuthSignInMethodAdded(ExternalAuthSignInMethodAddedPayload),
    /// Payload for the login email code mail.
    LoginEmailCode(LoginEmailCodePayload),
    /// Payload for the user invitation mail.
    UserInvitation(UserInvitationPayload),
}

impl MailTemplatePayload {
    /// Builds the payload for the register activation mail; `token` is the mailed link URL
    /// (or, for legacy rows, a bare token rendered onto the link page's fragment).
    pub fn register_activation(username: &str, token: &str, site_name: &str) -> Self {
        Self::RegisterActivation(RegisterActivationPayload {
            username: username.to_string(),
            token: token.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the contact-change confirmation mail sent to
    /// the new address; `token` is the mailed link URL (or a legacy bare token).
    pub fn contact_change_confirmation(username: &str, token: &str, site_name: &str) -> Self {
        Self::ContactChangeConfirmation(ContactChangeConfirmationPayload {
            username: username.to_string(),
            token: token.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the password reset mail; `token` is exchanged
    /// at the reset endpoint.
    pub fn password_reset(username: &str, token: &str, site_name: &str) -> Self {
        Self::PasswordReset(PasswordResetPayload {
            username: username.to_string(),
            token: token.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the security notice sent after a password
    /// reset has been applied; carries no token or link.
    pub fn password_reset_notice(username: &str, site_name: &str) -> Self {
        Self::PasswordResetNotice(PasswordResetNoticePayload {
            username: username.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the notice that an administrator removed the
    /// account's second factors; carries no token or link.
    pub fn second_factor_removed(username: &str, site_name: &str) -> Self {
        Self::SecondFactorRemoved(SecondFactorRemovedPayload {
            username: username.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the taken-address notice sent to the owner of an address someone
    /// tried to register with; carries no token or link.
    pub fn address_taken(username: &str, site_name: &str) -> Self {
        Self::AddressTaken(AddressTakenPayload {
            username: username.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the address-in-use notice sent to the owner of an address someone
    /// tried to change an account's address to; carries no token, link or account details.
    pub fn email_address_in_use(site_name: &str) -> Self {
        Self::EmailAddressInUse(EmailAddressInUsePayload {
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the notice sent to the previous address once
    /// the contact change has been confirmed.
    pub fn contact_change_notice(
        username: &str,
        previous_email: &str,
        new_email: &str,
        site_name: &str,
    ) -> Self {
        Self::ContactChangeNotice(ContactChangeNoticePayload {
            username: username.to_string(),
            previous_email: previous_email.to_string(),
            new_email: new_email.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the external-auth email verification mail;
    /// `expires_in` is a pre-formatted human-readable duration.
    pub fn external_auth_email_verification(
        email: &str,
        token: &str,
        provider_name: &str,
        external_account: &str,
        site_name: &str,
        expires_in: &str,
    ) -> Self {
        Self::ExternalAuthEmailVerification(ExternalAuthEmailVerificationPayload {
            email: email.to_string(),
            token: token.to_string(),
            provider_name: provider_name.to_string(),
            external_account: external_account.to_string(),
            site_name: site_name.to_string(),
            expires_in: expires_in.to_string(),
        })
    }

    /// Builds the payload for the notice that a new external sign-in method was linked.
    pub fn external_auth_sign_in_method_added(
        username: &str,
        provider_name: &str,
        external_account: &str,
        site_name: &str,
    ) -> Self {
        Self::ExternalAuthSignInMethodAdded(ExternalAuthSignInMethodAddedPayload {
            username: username.to_string(),
            provider_name: provider_name.to_string(),
            external_account: external_account.to_string(),
            site_name: site_name.to_string(),
        })
    }

    /// Builds the payload for the login email code mail; the template
    /// language stays at its default so rendering normalizes it.
    pub fn login_email_code(username: &str, code: &str, site_name: &str, expires_in: &str) -> Self {
        Self::LoginEmailCode(LoginEmailCodePayload {
            username: username.to_string(),
            code: code.to_string(),
            site_name: site_name.to_string(),
            expires_in: expires_in.to_string(),
            lang: default_mail_template_lang(),
        })
    }

    /// Builds the payload for the user invitation mail; `invitation_url` is
    /// the pre-authorized acceptance link built by the caller.
    pub fn user_invitation(
        email: &str,
        invitation_url: &str,
        site_name: &str,
        expires_in: &str,
    ) -> Self {
        Self::UserInvitation(UserInvitationPayload {
            email: email.to_string(),
            invitation_url: invitation_url.to_string(),
            site_name: site_name.to_string(),
            expires_in: expires_in.to_string(),
        })
    }

    /// Returns the template this payload renders under.
    #[must_use]
    pub const fn template(&self) -> MailTemplate {
        match self {
            Self::RegisterActivation(_) => MailTemplate::RegisterActivation,
            Self::ContactChangeConfirmation(_) => MailTemplate::ContactChangeConfirmation,
            Self::PasswordReset(_) => MailTemplate::PasswordReset,
            Self::PasswordResetNotice(_) => MailTemplate::PasswordResetNotice,
            Self::SecondFactorRemoved(_) => MailTemplate::SecondFactorRemoved,
            Self::AddressTaken(_) => MailTemplate::AddressTaken,
            Self::EmailAddressInUse(_) => MailTemplate::EmailAddressInUse,
            Self::ContactChangeNotice(_) => MailTemplate::ContactChangeNotice,
            Self::ExternalAuthEmailVerification(_) => MailTemplate::ExternalAuthEmailVerification,
            Self::ExternalAuthSignInMethodAdded(_) => MailTemplate::ExternalAuthSignInMethodAdded,
            Self::LoginEmailCode(_) => MailTemplate::LoginEmailCode,
            Self::UserInvitation(_) => MailTemplate::UserInvitation,
        }
    }

    /// Returns the outbox code this payload renders under.
    #[must_use]
    pub fn template_code(&self) -> MailTemplateCode {
        self.template().code()
    }

    /// The outbox draft of this mail: its template code, recipient name and stored payload.
    ///
    /// Forge's account flows fill the key, recipient address and supersede rule from the flow.
    ///
    /// # Errors
    /// Returns an error when the payload does not serialize.
    pub fn outbox_draft(&self, to_name: Option<&str>) -> Result<MailOutboxDraft> {
        Ok(MailOutboxDraft {
            template_code: self.template_code(),
            to_name: to_name.map(str::to_string),
            payload_json: self.to_stored()?,
        })
    }

    /// Serializes this payload into the JSON stored on the outbox row.
    pub fn to_stored(&self) -> Result<StoredMailPayload> {
        match self {
            Self::RegisterActivation(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::ContactChangeConfirmation(payload) => {
                serialize_payload(payload).map(StoredMailPayload)
            }
            Self::PasswordReset(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::PasswordResetNotice(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::SecondFactorRemoved(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::AddressTaken(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::EmailAddressInUse(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::ContactChangeNotice(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::ExternalAuthEmailVerification(payload) => {
                serialize_payload(payload).map(StoredMailPayload)
            }
            Self::ExternalAuthSignInMethodAdded(payload) => {
                serialize_payload(payload).map(StoredMailPayload)
            }
            Self::LoginEmailCode(payload) => serialize_payload(payload).map(StoredMailPayload),
            Self::UserInvitation(payload) => serialize_payload(payload).map(StoredMailPayload),
        }
    }

    /// Deserializes the JSON stored on an outbox row into the payload
    /// matching `template_code`; fails when the stored shape does not fit.
    pub fn from_stored(template: MailTemplate, payload: &StoredMailPayload) -> Result<Self> {
        match template {
            MailTemplate::RegisterActivation => Ok(Self::RegisterActivation(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
            MailTemplate::ContactChangeConfirmation => Ok(Self::ContactChangeConfirmation(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::PasswordReset => Ok(Self::PasswordReset(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
            MailTemplate::PasswordResetNotice => Ok(Self::PasswordResetNotice(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::SecondFactorRemoved => Ok(Self::SecondFactorRemoved(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::AddressTaken => Ok(Self::AddressTaken(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
            MailTemplate::EmailAddressInUse => Ok(Self::EmailAddressInUse(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
            MailTemplate::ContactChangeNotice => Ok(Self::ContactChangeNotice(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::ExternalAuthEmailVerification => Ok(Self::ExternalAuthEmailVerification(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::ExternalAuthSignInMethodAdded => Ok(Self::ExternalAuthSignInMethodAdded(
                deserialize_payload(template.code(), payload.as_ref())?,
            )),
            MailTemplate::LoginEmailCode => Ok(Self::LoginEmailCode(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
            MailTemplate::UserInvitation => Ok(Self::UserInvitation(deserialize_payload(
                template.code(),
                payload.as_ref(),
            )?)),
        }
    }
}
