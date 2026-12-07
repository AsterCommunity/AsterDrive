//! 配置子模块：`mail`。

use crate::config::RuntimeConfig;
use aster_forge_mail::{MailRuntimeSettings, MailTemplateCode};

pub use crate::config::definitions::{
    MAIL_FROM_ADDRESS_KEY, MAIL_FROM_NAME_KEY, MAIL_SECURITY_KEY, MAIL_SMTP_HOST_KEY,
    MAIL_SMTP_PASSWORD_KEY, MAIL_SMTP_PORT_KEY, MAIL_SMTP_USERNAME_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_ADDRESS_IN_USE_HTML_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_ADDRESS_IN_USE_SUBJECT_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT_KEY,
    MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML_KEY, MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML_KEY,
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT_KEY,
    MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML_KEY, MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT_KEY,
    MAIL_TEMPLATE_PASSWORD_RESET_HTML_KEY, MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML_KEY,
    MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT_KEY, MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT_KEY,
    MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML_KEY, MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT_KEY,
    MAIL_TEMPLATE_USER_INVITATION_HTML_KEY, MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY,
};

/// The mail templates Drive sends. Outbox rows store each one's [`MailTemplateCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailTemplate {
    /// Account activation after registration.
    RegisterActivation,
    /// Confirmation sent to a new contact address.
    ContactChangeConfirmation,
    /// Password reset link.
    PasswordReset,
    /// Notice that the password was reset.
    PasswordResetNotice,
    /// Notice sent to the old contact address after a change.
    ContactChangeNotice,
    /// Notice to an address another account owns that someone asked to change to it.
    ContactChangeAddressInUse,
    /// Email verification for an external sign-in.
    ExternalAuthEmailVerification,
    /// One-time sign-in code.
    LoginEmailCode,
    /// Invitation to create an account.
    UserInvitation,
}

impl MailTemplate {
    /// Every template, in registry order.
    pub const ALL: [Self; 9] = [
        Self::RegisterActivation,
        Self::ContactChangeConfirmation,
        Self::PasswordReset,
        Self::PasswordResetNotice,
        Self::ContactChangeNotice,
        Self::ContactChangeAddressInUse,
        Self::ExternalAuthEmailVerification,
        Self::LoginEmailCode,
        Self::UserInvitation,
    ];

    /// The stored template code text.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RegisterActivation => "register_activation",
            Self::ContactChangeConfirmation => "contact_change_confirmation",
            Self::PasswordReset => "password_reset",
            Self::PasswordResetNotice => "password_reset_notice",
            Self::ContactChangeNotice => "contact_change_notice",
            Self::ContactChangeAddressInUse => "contact_change_address_in_use",
            Self::ExternalAuthEmailVerification => "external_auth_email_verification",
            Self::LoginEmailCode => "login_email_code",
            Self::UserInvitation => "user_invitation",
        }
    }

    /// The code outbox rows of this template store.
    pub const fn code(self) -> MailTemplateCode {
        MailTemplateCode::new(self.as_str())
    }

    /// The template an outbox row's code names, `None` for a code Drive does not send.
    pub fn from_code(code: &MailTemplateCode) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|template| template.as_str() == code.as_str())
    }
}

/// Builds the outbound SMTP settings from the runtime config.
///
/// Missing values fall back to the defaults from `aster_forge_mail` (secure
/// port/TLS); an invalid stored port keeps the default port.
pub fn runtime_mail_settings(runtime_config: &RuntimeConfig) -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: runtime_config.get(MAIL_SMTP_HOST_KEY).unwrap_or_default(),
        smtp_port: runtime_config
            .get(MAIL_SMTP_PORT_KEY)
            .and_then(|raw| aster_forge_mail::parse_smtp_port(&raw))
            .unwrap_or(aster_forge_mail::DEFAULT_MAIL_SMTP_PORT),
        smtp_username: runtime_config
            .get(MAIL_SMTP_USERNAME_KEY)
            .unwrap_or_default(),
        smtp_password: runtime_config
            .get(MAIL_SMTP_PASSWORD_KEY)
            .unwrap_or_default(),
        from_address: runtime_config
            .get(MAIL_FROM_ADDRESS_KEY)
            .unwrap_or_default(),
        from_name: runtime_config.get(MAIL_FROM_NAME_KEY).unwrap_or_default(),
        encryption_enabled: runtime_config
            .get_bool_or(MAIL_SECURITY_KEY, aster_forge_mail::DEFAULT_MAIL_SECURITY),
    }
}

/// Runtime config key holding the subject template for `code`.
pub fn template_subject_key(code: MailTemplate) -> &'static str {
    match code {
        MailTemplate::RegisterActivation => MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT_KEY,
        MailTemplate::ContactChangeConfirmation => {
            MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT_KEY
        }
        MailTemplate::PasswordReset => MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT_KEY,
        MailTemplate::PasswordResetNotice => MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT_KEY,
        MailTemplate::ContactChangeNotice => MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT_KEY,
        MailTemplate::ContactChangeAddressInUse => {
            MAIL_TEMPLATE_CONTACT_CHANGE_ADDRESS_IN_USE_SUBJECT_KEY
        }
        MailTemplate::ExternalAuthEmailVerification => {
            MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT_KEY
        }
        MailTemplate::LoginEmailCode => MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT_KEY,
        MailTemplate::UserInvitation => MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY,
    }
}

/// Runtime config key holding the HTML body template for `code`.
pub fn template_html_key(code: MailTemplate) -> &'static str {
    match code {
        MailTemplate::RegisterActivation => MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML_KEY,
        MailTemplate::ContactChangeConfirmation => {
            MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML_KEY
        }
        MailTemplate::PasswordReset => MAIL_TEMPLATE_PASSWORD_RESET_HTML_KEY,
        MailTemplate::PasswordResetNotice => MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML_KEY,
        MailTemplate::ContactChangeNotice => MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML_KEY,
        MailTemplate::ContactChangeAddressInUse => {
            MAIL_TEMPLATE_CONTACT_CHANGE_ADDRESS_IN_USE_HTML_KEY
        }
        MailTemplate::ExternalAuthEmailVerification => {
            MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML_KEY
        }
        MailTemplate::LoginEmailCode => MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML_KEY,
        MailTemplate::UserInvitation => MAIL_TEMPLATE_USER_INVITATION_HTML_KEY,
    }
}

/// Built-in default subject line for `code`, embedded from the bundled
/// template files at compile time.
pub fn default_template_subject(code: MailTemplate) -> &'static str {
    match code {
        MailTemplate::RegisterActivation => {
            include_str!("mail_templates/register_activation.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeConfirmation => {
            include_str!("mail_templates/contact_change_confirmation.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::PasswordReset => {
            include_str!("mail_templates/password_reset.subject.txt").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::PasswordResetNotice => {
            include_str!("mail_templates/password_reset_notice.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeNotice => {
            include_str!("mail_templates/contact_change_notice.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeAddressInUse => {
            include_str!("mail_templates/contact_change_address_in_use.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ExternalAuthEmailVerification => {
            include_str!("mail_templates/external_auth_email_verification.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::LoginEmailCode => include_str!("mail_templates/login_email_code.subject.txt")
            .trim_end_matches(['\r', '\n']),
        MailTemplate::UserInvitation => include_str!("mail_templates/user_invitation.subject.txt")
            .trim_end_matches(['\r', '\n']),
    }
}

/// Built-in default HTML body for `code`, embedded from the bundled template
/// files at compile time.
pub fn default_template_html(code: MailTemplate) -> &'static str {
    match code {
        MailTemplate::RegisterActivation => {
            include_str!("mail_templates/register_activation.html").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeConfirmation => {
            include_str!("mail_templates/contact_change_confirmation.html")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::PasswordReset => {
            include_str!("mail_templates/password_reset.html").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::PasswordResetNotice => {
            include_str!("mail_templates/password_reset_notice.html").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeNotice => {
            include_str!("mail_templates/contact_change_notice.html").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ContactChangeAddressInUse => {
            include_str!("mail_templates/contact_change_address_in_use.html")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::ExternalAuthEmailVerification => {
            include_str!("mail_templates/external_auth_email_verification.html")
                .trim_end_matches(['\r', '\n'])
        }
        MailTemplate::LoginEmailCode => {
            include_str!("mail_templates/login_email_code.html").trim_end_matches(['\r', '\n'])
        }
        MailTemplate::UserInvitation => {
            include_str!("mail_templates/user_invitation.html").trim_end_matches(['\r', '\n'])
        }
    }
}

/// Effective subject for `code`: the configured template, or the built-in
/// default when the runtime value is missing or blank.
pub fn template_subject(runtime_config: &RuntimeConfig, code: MailTemplate) -> String {
    runtime_config
        .get(template_subject_key(code))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default_template_subject(code).to_string())
}

/// Effective HTML body for `code`: the configured template, or the built-in
/// default when the runtime value is missing or blank.
pub fn template_html(runtime_config: &RuntimeConfig, code: MailTemplate) -> String {
    runtime_config
        .get(template_html_key(code))
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default_template_html(code).to_string())
}

#[cfg(test)]
mod tests {
    use super::MailTemplate;
    use super::{
        MAIL_SECURITY_KEY, MAIL_SMTP_PORT_KEY, default_template_subject, runtime_mail_settings,
        template_html, template_subject,
    };
    use crate::config::RuntimeConfig;
    use crate::config::definitions::CONFIG_CATEGORY_MAIL_CONFIG;
    use aster_forge_config::SystemConfigEntry;
    use chrono::Utc;

    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: aster_forge_config::ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: aster_forge_config::ConfigSource::System,
            visibility: aster_forge_config::ConfigVisibility::Private,
            namespace: String::new(),
            category: CONFIG_CATEGORY_MAIL_CONFIG.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn runtime_mail_settings_use_secure_defaults_when_config_missing() {
        let runtime_config = RuntimeConfig::new();
        let settings = runtime_mail_settings(&runtime_config);

        assert_eq!(settings.smtp_port, aster_forge_mail::DEFAULT_MAIL_SMTP_PORT);
        assert_eq!(
            settings.encryption_enabled,
            aster_forge_mail::DEFAULT_MAIL_SECURITY
        );
    }

    #[test]
    fn runtime_mail_settings_read_boolean_security_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(MAIL_SMTP_PORT_KEY, "465"));
        runtime_config.apply(config_model(MAIL_SECURITY_KEY, "false"));

        let settings = runtime_mail_settings(&runtime_config);

        assert_eq!(settings.smtp_port, 465);
        assert!(!settings.encryption_enabled);
    }

    #[test]
    fn normalize_mail_security_config_value_normalizes_boolean_values() {
        assert_eq!(
            aster_forge_mail::normalize_mail_security_config_value(" true ").unwrap(),
            "true"
        );
        assert_eq!(
            aster_forge_mail::normalize_mail_security_config_value("OFF").unwrap(),
            "false"
        );
    }

    #[test]
    fn template_defaults_are_used_when_runtime_config_missing() {
        let runtime_config = RuntimeConfig::new();

        assert_eq!(
            template_subject(&runtime_config, MailTemplate::RegisterActivation),
            default_template_subject(MailTemplate::RegisterActivation)
        );
        assert!(
            template_html(&runtime_config, MailTemplate::RegisterActivation)
                .starts_with("<!doctype html>")
        );
        assert!(
            template_html(&runtime_config, MailTemplate::RegisterActivation)
                .contains("{{verification_url}}")
        );
    }

    #[test]
    fn normalize_mail_template_subject_rejects_newlines() {
        assert!(
            aster_forge_mail::normalize_mail_template_subject_config_value("hello\nworld").is_err()
        );
    }

    #[test]
    fn normalize_mail_template_body_normalizes_crlf() {
        assert_eq!(
            aster_forge_mail::normalize_mail_template_body_config_value("line1\r\nline2").unwrap(),
            "line1\nline2"
        );
    }
}
