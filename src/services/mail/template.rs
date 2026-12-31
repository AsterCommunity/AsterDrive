//! 服务模块：`mail::template`。

use std::sync::OnceLock;

use serde::{Serialize, de::DeserializeOwned};

use crate::config::{RuntimeConfig, branding, mail, site_url};
use crate::errors::{AsterError, MapAsterErr, Result};
use aster_forge_mail::{
    MailTemplateCatalog, MailTemplateCatalogBuilder, MailTemplateCatalogError, MailTemplateCode,
    MailTemplateDefinition, RenderedMail, StoredMailPayload, TemplatePlaceholderSet,
    TemplateVariableGroup, TemplateVariableSpec, render_template,
};
use aster_forge_utils::html::escape_html;

mod payload;

pub use payload::*;

/// One of the mails AsterDrive sends: its outbox code and its editable subject/body settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailTemplate {
    /// The account activation link after registration.
    RegisterActivation,
    /// The confirmation link for a new email address.
    ContactChangeConfirmation,
    /// The password reset link.
    PasswordReset,
    /// The notice that the password was reset.
    PasswordResetNotice,
    /// The notice that an administrator removed the account's second factors.
    SecondFactorRemoved,
    /// The notice to the owner of an address someone tried to register with.
    AddressTaken,
    /// The notice to the owner of an address someone tried to change an account's address to.
    EmailAddressInUse,
    /// The notice to the old address that the email address changed.
    ContactChangeNotice,
    /// The confirmation link for an external sign-in's email address.
    ExternalAuthEmailVerification,
    /// The notice that a new external sign-in method was linked to the account.
    ExternalAuthSignInMethodAdded,
    /// The email sign-in code.
    LoginEmailCode,
    /// The invitation to create an account.
    UserInvitation,
}

impl MailTemplate {
    /// Every template, in registry order.
    pub const ALL: [Self; 12] = [
        Self::RegisterActivation,
        Self::ContactChangeConfirmation,
        Self::PasswordReset,
        Self::PasswordResetNotice,
        Self::SecondFactorRemoved,
        Self::AddressTaken,
        Self::EmailAddressInUse,
        Self::ContactChangeNotice,
        Self::ExternalAuthEmailVerification,
        Self::ExternalAuthSignInMethodAdded,
        Self::LoginEmailCode,
        Self::UserInvitation,
    ];

    /// The code an outbox row stores for this template.
    #[must_use]
    pub const fn code(self) -> MailTemplateCode {
        MailTemplateCode::new(match self {
            Self::RegisterActivation => "register_activation",
            Self::ContactChangeConfirmation => "contact_change_confirmation",
            Self::PasswordReset => "password_reset",
            Self::PasswordResetNotice => "password_reset_notice",
            Self::SecondFactorRemoved => "second_factor_removed",
            Self::AddressTaken => "address_taken",
            Self::EmailAddressInUse => "email_address_in_use",
            Self::ContactChangeNotice => "contact_change_notice",
            Self::ExternalAuthEmailVerification => "external_auth_email_verification",
            Self::ExternalAuthSignInMethodAdded => "external_auth_sign_in_method_added",
            Self::LoginEmailCode => "login_email_code",
            Self::UserInvitation => "user_invitation",
        })
    }

    /// The template an outbox row's code names, if it is one of AsterDrive's.
    #[must_use]
    pub fn from_code(code: &MailTemplateCode) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|template| template.code() == *code)
    }
}

const USERNAME_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "username",
    "settings_template_variable_username_label",
    "settings_template_variable_username_desc",
);
const EMAIL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "email",
    "settings_template_variable_email_label",
    "settings_template_variable_email_desc",
);
const VERIFICATION_URL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "verification_url",
    "settings_template_variable_verification_url_label",
    "settings_template_variable_verification_url_desc",
);
const RESET_URL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "reset_url",
    "settings_template_variable_reset_url_label",
    "settings_template_variable_reset_url_desc",
);
const SITE_NAME_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "site_name",
    "settings_template_variable_site_name_label",
    "settings_template_variable_site_name_desc",
);
const PREVIOUS_EMAIL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "previous_email",
    "settings_template_variable_previous_email_label",
    "settings_template_variable_previous_email_desc",
);
const NEW_EMAIL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "new_email",
    "settings_template_variable_new_email_label",
    "settings_template_variable_new_email_desc",
);
const PROVIDER_NAME_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "provider_name",
    "settings_template_variable_provider_name_label",
    "settings_template_variable_provider_name_desc",
);
const EXTERNAL_ACCOUNT_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "external_account",
    "settings_template_variable_external_account_label",
    "settings_template_variable_external_account_desc",
);
const EXPIRES_IN_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "expires_in",
    "settings_template_variable_expires_in_label",
    "settings_template_variable_expires_in_desc",
);
const CODE_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "code",
    "settings_template_variable_code_label",
    "settings_template_variable_code_desc",
);
const LANG_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "lang",
    "settings_template_variable_lang_label",
    "settings_template_variable_lang_desc",
);
const INVITATION_URL_VARIABLE: TemplateVariableSpec = TemplateVariableSpec::new(
    "invitation_url",
    "settings_template_variable_invitation_url_label",
    "settings_template_variable_invitation_url_desc",
);

const REGISTER_ACTIVATION_VARIABLES: &[TemplateVariableSpec] = &[
    USERNAME_VARIABLE,
    VERIFICATION_URL_VARIABLE,
    SITE_NAME_VARIABLE,
];
const CONTACT_CHANGE_CONFIRMATION_VARIABLES: &[TemplateVariableSpec] = &[
    USERNAME_VARIABLE,
    VERIFICATION_URL_VARIABLE,
    SITE_NAME_VARIABLE,
];
const PASSWORD_RESET_VARIABLES: &[TemplateVariableSpec] =
    &[USERNAME_VARIABLE, RESET_URL_VARIABLE, SITE_NAME_VARIABLE];
const PASSWORD_RESET_NOTICE_VARIABLES: &[TemplateVariableSpec] =
    &[USERNAME_VARIABLE, SITE_NAME_VARIABLE];
const SECOND_FACTOR_REMOVED_VARIABLES: &[TemplateVariableSpec] =
    &[USERNAME_VARIABLE, SITE_NAME_VARIABLE];
const ADDRESS_TAKEN_VARIABLES: &[TemplateVariableSpec] = &[USERNAME_VARIABLE, SITE_NAME_VARIABLE];
const EMAIL_ADDRESS_IN_USE_VARIABLES: &[TemplateVariableSpec] = &[SITE_NAME_VARIABLE];
const CONTACT_CHANGE_NOTICE_VARIABLES: &[TemplateVariableSpec] = &[
    USERNAME_VARIABLE,
    PREVIOUS_EMAIL_VARIABLE,
    NEW_EMAIL_VARIABLE,
    SITE_NAME_VARIABLE,
];
const EXTERNAL_AUTH_EMAIL_VERIFICATION_VARIABLES: &[TemplateVariableSpec] = &[
    EMAIL_VARIABLE,
    VERIFICATION_URL_VARIABLE,
    PROVIDER_NAME_VARIABLE,
    EXTERNAL_ACCOUNT_VARIABLE,
    SITE_NAME_VARIABLE,
    EXPIRES_IN_VARIABLE,
];
const EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_VARIABLES: &[TemplateVariableSpec] = &[
    USERNAME_VARIABLE,
    PROVIDER_NAME_VARIABLE,
    EXTERNAL_ACCOUNT_VARIABLE,
    SITE_NAME_VARIABLE,
];
const LOGIN_EMAIL_CODE_VARIABLES: &[TemplateVariableSpec] = &[
    USERNAME_VARIABLE,
    CODE_VARIABLE,
    SITE_NAME_VARIABLE,
    EXPIRES_IN_VARIABLE,
    LANG_VARIABLE,
];
const USER_INVITATION_VARIABLES: &[TemplateVariableSpec] = &[
    EMAIL_VARIABLE,
    INVITATION_URL_VARIABLE,
    SITE_NAME_VARIABLE,
    EXPIRES_IN_VARIABLE,
];

const MAIL_TEMPLATE_DEFINITIONS: &[MailTemplateDefinition] = &[
    MailTemplateDefinition::new(
        MailTemplate::RegisterActivation.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_register_activation",
        REGISTER_ACTIVATION_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::ContactChangeConfirmation.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_contact_change_confirmation",
        CONTACT_CHANGE_CONFIRMATION_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::PasswordReset.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_password_reset",
        PASSWORD_RESET_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::PasswordResetNotice.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_password_reset_notice",
        PASSWORD_RESET_NOTICE_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::SecondFactorRemoved.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_second_factor_removed",
        SECOND_FACTOR_REMOVED_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::AddressTaken.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_address_taken",
        ADDRESS_TAKEN_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::EmailAddressInUse.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_email_address_in_use",
        EMAIL_ADDRESS_IN_USE_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::ContactChangeNotice.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_contact_change_notice",
        CONTACT_CHANGE_NOTICE_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::ExternalAuthEmailVerification.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_external_auth_email_verification",
        EXTERNAL_AUTH_EMAIL_VERIFICATION_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::ExternalAuthSignInMethodAdded.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_external_auth_sign_in_method_added",
        EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::LoginEmailCode.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_login_email_code",
        LOGIN_EMAIL_CODE_VARIABLES,
    ),
    MailTemplateDefinition::new(
        MailTemplate::UserInvitation.code(),
        crate::config::definitions::CONFIG_CATEGORY_MAIL_TEMPLATE,
        "settings_mail_template_group_user_invitation",
        USER_INVITATION_VARIABLES,
    ),
];

/// Registers every built-in template definition into the shared Forge mail template catalog.
pub fn register_mail_templates(builder: &mut MailTemplateCatalogBuilder) {
    builder.register_all(MAIL_TEMPLATE_DEFINITIONS);
}

fn mail_template_catalog() -> Result<&'static MailTemplateCatalog> {
    static CATALOG: OnceLock<std::result::Result<MailTemplateCatalog, MailTemplateCatalogError>> =
        OnceLock::new();
    CATALOG
        .get_or_init(|| MailTemplateCatalog::from_registrars(&[register_mail_templates]))
        .as_ref()
        .map_err(|error| {
            AsterError::internal_error(format!("invalid mail template registry: {error}"))
        })
}

/// Validates that every template declares unique codes and known variables.
///
/// Invoked at startup so a bad built-in template definition fails fast
/// instead of producing broken admin settings or renders.
pub fn validate_template_registry() -> Result<()> {
    MailTemplateCatalog::validate_registrars(&[register_mail_templates]).map_err(|error| {
        AsterError::internal_error(format!("invalid mail template registry: {error}"))
    })
}

/// Lists the mail template variable groups exposed in admin settings.
pub fn template_variable_groups() -> Result<Vec<TemplateVariableGroup>> {
    Ok(mail_template_catalog()?.variable_groups())
}

/// Renders the subject and HTML body for `template_code` from a stored payload.
///
/// Decodes the payload, builds raw and HTML-escaped placeholder sets, and
/// fills in the subject and HTML templates configured in runtime config; the
/// plain-text body is derived from the rendered HTML. Link variables such as
/// `verification_url` and `reset_url` are built here from the token embedded
/// in the payload.
pub fn render(
    runtime_config: &RuntimeConfig,
    template_code: MailTemplateCode,
    payload: &StoredMailPayload,
) -> Result<RenderedMail> {
    let template = MailTemplate::from_code(&template_code).ok_or_else(|| {
        AsterError::internal_error(format!(
            "mail template code {} is not registered",
            template_code.as_str()
        ))
    })?;
    let placeholders = match MailTemplatePayload::from_stored(template, payload)? {
        MailTemplatePayload::RegisterActivation(payload) => {
            let verification_url = verification_link(runtime_config, &payload.token);
            TemplatePlaceholderSet::new(
                vec![
                    ("username", payload.username.clone()),
                    ("verification_url", verification_url.clone()),
                    ("site_name", payload.site_name.clone()),
                ],
                vec![
                    ("username", escape_html(&payload.username)),
                    ("verification_url", escape_html(&verification_url)),
                    ("site_name", escape_html(&payload.site_name)),
                ],
            )
        }
        MailTemplatePayload::ContactChangeConfirmation(payload) => {
            let verification_url = verification_link(runtime_config, &payload.token);
            TemplatePlaceholderSet::new(
                vec![
                    ("username", payload.username.clone()),
                    ("verification_url", verification_url.clone()),
                    ("site_name", payload.site_name.clone()),
                ],
                vec![
                    ("username", escape_html(&payload.username)),
                    ("verification_url", escape_html(&verification_url)),
                    ("site_name", escape_html(&payload.site_name)),
                ],
            )
        }
        MailTemplatePayload::PasswordReset(payload) => {
            let reset_url = password_reset_link(runtime_config, &payload.token);
            TemplatePlaceholderSet::new(
                vec![
                    ("username", payload.username.clone()),
                    ("reset_url", reset_url.clone()),
                    ("site_name", payload.site_name.clone()),
                ],
                vec![
                    ("username", escape_html(&payload.username)),
                    ("reset_url", escape_html(&reset_url)),
                    ("site_name", escape_html(&payload.site_name)),
                ],
            )
        }
        MailTemplatePayload::PasswordResetNotice(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("site_name", payload.site_name.clone()),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("site_name", escape_html(&payload.site_name)),
            ],
        ),
        MailTemplatePayload::SecondFactorRemoved(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("site_name", payload.site_name.clone()),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("site_name", escape_html(&payload.site_name)),
            ],
        ),
        MailTemplatePayload::AddressTaken(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("site_name", payload.site_name.clone()),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("site_name", escape_html(&payload.site_name)),
            ],
        ),
        MailTemplatePayload::EmailAddressInUse(payload) => TemplatePlaceholderSet::new(
            vec![("site_name", payload.site_name.clone())],
            vec![("site_name", escape_html(&payload.site_name))],
        ),
        MailTemplatePayload::ContactChangeNotice(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("previous_email", payload.previous_email.clone()),
                ("new_email", payload.new_email.clone()),
                ("site_name", payload.site_name.clone()),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("previous_email", escape_html(&payload.previous_email)),
                ("new_email", escape_html(&payload.new_email)),
                ("site_name", escape_html(&payload.site_name)),
            ],
        ),
        MailTemplatePayload::ExternalAuthEmailVerification(payload) => {
            let verification_url =
                external_auth_email_verification_link(runtime_config, &payload.token);
            TemplatePlaceholderSet::new(
                vec![
                    ("email", payload.email.clone()),
                    ("verification_url", verification_url.clone()),
                    ("provider_name", payload.provider_name.clone()),
                    ("external_account", payload.external_account.clone()),
                    ("site_name", payload.site_name.clone()),
                    ("expires_in", payload.expires_in.clone()),
                ],
                vec![
                    ("email", escape_html(&payload.email)),
                    ("verification_url", escape_html(&verification_url)),
                    ("provider_name", escape_html(&payload.provider_name)),
                    ("external_account", escape_html(&payload.external_account)),
                    ("site_name", escape_html(&payload.site_name)),
                    ("expires_in", escape_html(&payload.expires_in)),
                ],
            )
        }
        MailTemplatePayload::ExternalAuthSignInMethodAdded(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("provider_name", payload.provider_name.clone()),
                ("external_account", payload.external_account.clone()),
                ("site_name", payload.site_name.clone()),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("provider_name", escape_html(&payload.provider_name)),
                ("external_account", escape_html(&payload.external_account)),
                ("site_name", escape_html(&payload.site_name)),
            ],
        ),
        MailTemplatePayload::LoginEmailCode(payload) => TemplatePlaceholderSet::new(
            vec![
                ("username", payload.username.clone()),
                ("code", payload.code.clone()),
                ("site_name", payload.site_name.clone()),
                ("expires_in", payload.expires_in.clone()),
                ("lang", normalize_mail_template_lang(&payload.lang)),
            ],
            vec![
                ("username", escape_html(&payload.username)),
                ("code", escape_html(&payload.code)),
                ("site_name", escape_html(&payload.site_name)),
                ("expires_in", escape_html(&payload.expires_in)),
                (
                    "lang",
                    escape_html(normalize_mail_template_lang(&payload.lang)),
                ),
            ],
        ),
        MailTemplatePayload::UserInvitation(payload) => TemplatePlaceholderSet::new(
            vec![
                ("email", payload.email.clone()),
                ("invitation_url", payload.invitation_url.clone()),
                ("site_name", payload.site_name.clone()),
                ("expires_in", payload.expires_in.clone()),
            ],
            vec![
                ("email", escape_html(&payload.email)),
                ("invitation_url", escape_html(&payload.invitation_url)),
                ("site_name", escape_html(&payload.site_name)),
                ("expires_in", escape_html(&payload.expires_in)),
            ],
        ),
    };

    Ok(render_template(
        &mail::template_subject(runtime_config, template_code.clone()),
        &mail::template_html(runtime_config, template_code),
        &placeholders,
    ))
}

fn serialize_payload<T: Serialize>(payload: &T) -> Result<String> {
    serde_json::to_string(payload).map_aster_err_ctx(
        "failed to serialize mail payload",
        AsterError::internal_error,
    )
}

fn default_external_auth_provider_name() -> String {
    "single sign-on provider".to_string()
}

fn default_site_name() -> String {
    branding::DEFAULT_BRANDING_TITLE.to_string()
}

fn default_external_auth_expires_in() -> String {
    "30 minutes".to_string()
}

fn default_login_email_code_expires_in() -> String {
    "10 minutes".to_string()
}

fn default_user_invitation_expires_in() -> String {
    "72 hours".to_string()
}

fn default_mail_template_lang() -> String {
    "en".to_string()
}

fn normalize_mail_template_lang(value: &str) -> String {
    let normalized = value.trim();
    if normalized.is_empty()
        || !normalized
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
    {
        return default_mail_template_lang();
    }
    normalized.to_string()
}

fn deserialize_payload<T: DeserializeOwned>(
    template_code: MailTemplateCode,
    payload_json: &str,
) -> Result<T> {
    serde_json::from_str(payload_json).map_aster_err_ctx(
        &format!("failed to decode {} mail payload", template_code.as_str()),
        AsterError::internal_error,
    )
}

fn verification_link(runtime_config: &RuntimeConfig, token: &str) -> String {
    // New rows store Forge's complete link URL (its page plus the token fragment); legacy rows
    // store the bare token, rendered onto the same fragment page the frontend reads.
    if token.starts_with("http://") || token.starts_with("https://") {
        return token.to_string();
    }
    site_url::public_app_url_or_path(
        runtime_config,
        &format!("/login#token={}", urlencoding::encode(token)),
    )
}

fn password_reset_link(runtime_config: &RuntimeConfig, token: &str) -> String {
    if token.starts_with("http://") || token.starts_with("https://") {
        return token.to_string();
    }
    site_url::public_app_url_or_path(
        runtime_config,
        &format!("/reset-password#token={}", urlencoding::encode(token)),
    )
}

fn external_auth_email_verification_link(runtime_config: &RuntimeConfig, token: &str) -> String {
    // New rows store Forge's complete mail-step URL (its page plus `#token=...&pending=...`);
    // legacy rows store the bare token and keep the old confirmation route.
    if token.starts_with("http://") || token.starts_with("https://") {
        return token.to_string();
    }
    site_url::public_app_url_or_path(
        runtime_config,
        &format!(
            "/api/v1/auth/external-auth/email-verification/confirm?token={}",
            urlencoding::encode(token)
        ),
    )
}

#[cfg(test)]
mod tests;
