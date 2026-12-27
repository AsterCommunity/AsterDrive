//! Mail runtime settings: the SMTP connection settings and the editable template overrides.

use aster_forge_config::system::ConfigKey;
use aster_forge_mail::{
    MailFromAddress, MailFromName, MailRuntimeSettings, MailSecurity, MailTemplateBody,
    MailTemplateCode, MailTemplateSubject, SmtpHost, SmtpPort,
};
use aster_forge_utils::setting::Switch;

use crate::config::RuntimeConfig;
use crate::config::definitions::{
    CONFIG_CATEGORY_MAIL_CONFIG, CONFIG_CATEGORY_MAIL_TEMPLATE, Product,
};
use crate::config::settings::read_or_default;

aster_forge_config::define_config_group! {
    /// The SMTP and mail template settings.
    pub group Mail: ConfigGroup<Product>;
    /// SMTP server hostname used for transactional email delivery.
    pub const MAIL_SMTP_HOST: SmtpHost = ("mail_smtp_host", SmtpHost::default)
        .i18n("settings_item_mail_smtp_host_label", "settings_item_mail_smtp_host_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("SMTP server hostname used for transactional email delivery");
    /// SMTP server port used for transactional email delivery.
    pub const MAIL_SMTP_PORT: SmtpPort = ("mail_smtp_port", || aster_forge_mail::DEFAULT_MAIL_SMTP_PORT)
        .i18n("settings_item_mail_smtp_port_label", "settings_item_mail_smtp_port_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("SMTP server port used for transactional email delivery");
    /// SMTP username for authenticated mail delivery.
    pub const MAIL_SMTP_USERNAME: String = ("mail_smtp_username", String::new)
        .i18n("settings_item_mail_smtp_username_label", "settings_item_mail_smtp_username_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("SMTP username for authenticated mail delivery");
    /// SMTP password for authenticated mail delivery.
    pub const MAIL_SMTP_PASSWORD: String = ("mail_smtp_password", String::new)
        .i18n("settings_item_mail_smtp_password_label", "settings_item_mail_smtp_password_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("SMTP password for authenticated mail delivery")
        .sensitive();
    /// From address used for account activation and contact verification email.
    pub const MAIL_FROM_ADDRESS: MailFromAddress = ("mail_from_address", MailFromAddress::default)
        .i18n("settings_item_mail_from_address_label", "settings_item_mail_from_address_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("From address used for account activation and contact verification email");
    /// Display name used for account activation and contact verification email.
    pub const MAIL_FROM_NAME: MailFromName = ("mail_from_name", || MailFromName::from_static("AsterDrive"))
        .i18n("settings_item_mail_from_name_label", "settings_item_mail_from_name_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("Display name used for account activation and contact verification email");
    /// Whether SMTP uses encryption.
    pub const MAIL_SECURITY: Switch = ("mail_security", || Switch::from(aster_forge_mail::DEFAULT_MAIL_SECURITY.encrypts()))
        .i18n("settings_item_mail_security_label", "settings_item_mail_security_desc")
        .in_category(CONFIG_CATEGORY_MAIL_CONFIG)
        .described("Whether SMTP uses encryption. Port 465 uses implicit SSL/TLS; other ports use STARTTLS when enabled");
    /// Subject template for registration activation emails.
    pub const MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT: MailTemplateSubject = ("mail_template_register_activation_subject", default_template_subject_register_activation)
        .i18n("settings_item_mail_template_register_activation_subject_label", "settings_item_mail_template_register_activation_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for registration activation emails");
    /// HTML template for registration activation emails.
    pub const MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML: MailTemplateBody = ("mail_template_register_activation_html", default_template_html_register_activation)
        .i18n("settings_item_mail_template_register_activation_html_label", "settings_item_mail_template_register_activation_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for registration activation emails. Prefer a complete HTML document for best client compatibility");
    /// Subject template for contact change confirmation emails.
    pub const MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT: MailTemplateSubject = ("mail_template_contact_change_confirmation_subject", default_template_subject_contact_change_confirmation)
        .i18n("settings_item_mail_template_contact_change_confirmation_subject_label", "settings_item_mail_template_contact_change_confirmation_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for contact change confirmation emails");
    /// HTML template for contact change confirmation emails.
    pub const MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML: MailTemplateBody = ("mail_template_contact_change_confirmation_html", default_template_html_contact_change_confirmation)
        .i18n("settings_item_mail_template_contact_change_confirmation_html_label", "settings_item_mail_template_contact_change_confirmation_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for contact change confirmation emails. Prefer a complete HTML document for best client compatibility");
    /// Subject template for password reset emails.
    pub const MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT: MailTemplateSubject = ("mail_template_password_reset_subject", default_template_subject_password_reset)
        .i18n("settings_item_mail_template_password_reset_subject_label", "settings_item_mail_template_password_reset_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for password reset emails");
    /// HTML template for password reset emails.
    pub const MAIL_TEMPLATE_PASSWORD_RESET_HTML: MailTemplateBody = ("mail_template_password_reset_html", default_template_html_password_reset)
        .i18n("settings_item_mail_template_password_reset_html_label", "settings_item_mail_template_password_reset_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for password reset emails. Prefer a complete HTML document for best client compatibility");
    /// Subject template for password reset confirmation emails.
    pub const MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT: MailTemplateSubject = ("mail_template_password_reset_notice_subject", default_template_subject_password_reset_notice)
        .i18n("settings_item_mail_template_password_reset_notice_subject_label", "settings_item_mail_template_password_reset_notice_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for password reset confirmation emails");
    /// HTML template for password reset confirmation emails.
    pub const MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML: MailTemplateBody = ("mail_template_password_reset_notice_html", default_template_html_password_reset_notice)
        .i18n("settings_item_mail_template_password_reset_notice_html_label", "settings_item_mail_template_password_reset_notice_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for password reset confirmation emails. Prefer a complete HTML document for best client compatibility");
    /// Subject template for second-factor removal notices.
    pub const MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_SUBJECT: MailTemplateSubject = ("mail_template_second_factor_removed_subject", default_template_subject_second_factor_removed)
        .i18n("settings_item_mail_template_second_factor_removed_subject_label", "settings_item_mail_template_second_factor_removed_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for second-factor removal notices");
    /// HTML template for second-factor removal notices.
    pub const MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_HTML: MailTemplateBody = ("mail_template_second_factor_removed_html", default_template_html_second_factor_removed)
        .i18n("settings_item_mail_template_second_factor_removed_html_label", "settings_item_mail_template_second_factor_removed_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for second-factor removal notices. Prefer a complete HTML document for best client compatibility");
    /// Subject template for taken-address notices sent to the owner of an address someone tried
    /// to register.
    pub const MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT: MailTemplateSubject = ("mail_template_address_taken_subject", default_template_subject_address_taken)
        .i18n("settings_item_mail_template_address_taken_subject_label", "settings_item_mail_template_address_taken_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for taken-address notices sent to the owner of an address someone tried to register");
    /// HTML template for taken-address notices sent to the owner of an address someone tried to
    /// register.
    pub const MAIL_TEMPLATE_ADDRESS_TAKEN_HTML: MailTemplateBody = ("mail_template_address_taken_html", default_template_html_address_taken)
        .i18n("settings_item_mail_template_address_taken_html_label", "settings_item_mail_template_address_taken_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for taken-address notices sent to the owner of an address someone tried to register. Prefer a complete HTML document for best client compatibility");
    /// Subject template for notices that an address is already in use by another account.
    pub const MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT: MailTemplateSubject = ("mail_template_email_address_in_use_subject", default_template_subject_email_address_in_use)
        .i18n("settings_item_mail_template_email_address_in_use_subject_label", "settings_item_mail_template_email_address_in_use_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for notices that an email address is already in use by another account");
    /// HTML template for notices that an address is already in use by another account.
    pub const MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML: MailTemplateBody = ("mail_template_email_address_in_use_html", default_template_html_email_address_in_use)
        .i18n("settings_item_mail_template_email_address_in_use_html_label", "settings_item_mail_template_email_address_in_use_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for notices that an email address is already in use by another account. Prefer a complete HTML document for best client compatibility");
    /// Subject template for previous-address email change notices.
    pub const MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT: MailTemplateSubject = ("mail_template_contact_change_notice_subject", default_template_subject_contact_change_notice)
        .i18n("settings_item_mail_template_contact_change_notice_subject_label", "settings_item_mail_template_contact_change_notice_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for previous-address email change notices");
    /// HTML template for previous-address email change notices.
    pub const MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML: MailTemplateBody = ("mail_template_contact_change_notice_html", default_template_html_contact_change_notice)
        .i18n("settings_item_mail_template_contact_change_notice_html_label", "settings_item_mail_template_contact_change_notice_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for previous-address email change notices. Prefer a complete HTML document for best client compatibility");
    /// Subject template for external auth email verification emails.
    pub const MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT: MailTemplateSubject = ("mail_template_external_auth_email_verification_subject", default_template_subject_external_auth_email_verification)
        .i18n("settings_item_mail_template_external_auth_email_verification_subject_label", "settings_item_mail_template_external_auth_email_verification_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for external auth email verification emails");
    /// HTML template for external auth email verification emails.
    pub const MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML: MailTemplateBody = ("mail_template_external_auth_email_verification_html", default_template_html_external_auth_email_verification)
        .i18n("settings_item_mail_template_external_auth_email_verification_html_label", "settings_item_mail_template_external_auth_email_verification_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for external auth email verification emails. Prefer a complete HTML document for best client compatibility");
    /// Subject template for new external sign-in method notices.
    pub const MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT: MailTemplateSubject = ("mail_template_external_auth_sign_in_method_added_subject", default_template_subject_external_auth_sign_in_method_added)
        .i18n("settings_item_mail_template_external_auth_sign_in_method_added_subject_label", "settings_item_mail_template_external_auth_sign_in_method_added_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for new external sign-in method notices");
    /// HTML template for new external sign-in method notices.
    pub const MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML: MailTemplateBody = ("mail_template_external_auth_sign_in_method_added_html", default_template_html_external_auth_sign_in_method_added)
        .i18n("settings_item_mail_template_external_auth_sign_in_method_added_html_label", "settings_item_mail_template_external_auth_sign_in_method_added_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for new external sign-in method notices. Prefer a complete HTML document for best client compatibility");
    /// Subject template for login email code messages.
    pub const MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT: MailTemplateSubject = ("mail_template_login_email_code_subject", default_template_subject_login_email_code)
        .i18n("settings_item_mail_template_login_email_code_subject_label", "settings_item_mail_template_login_email_code_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for login email code messages");
    /// HTML template for login email code messages.
    pub const MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML: MailTemplateBody = ("mail_template_login_email_code_html", default_template_html_login_email_code)
        .i18n("settings_item_mail_template_login_email_code_html_label", "settings_item_mail_template_login_email_code_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for login email code messages. Prefer a complete HTML document for best client compatibility");
    /// Subject template for user invitation emails.
    pub const MAIL_TEMPLATE_USER_INVITATION_SUBJECT: MailTemplateSubject = ("mail_template_user_invitation_subject", default_template_subject_user_invitation)
        .i18n("settings_item_mail_template_user_invitation_subject_label", "settings_item_mail_template_user_invitation_subject_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("Subject template for user invitation emails");
    /// HTML template for user invitation emails.
    pub const MAIL_TEMPLATE_USER_INVITATION_HTML: MailTemplateBody = ("mail_template_user_invitation_html", default_template_html_user_invitation)
        .i18n("settings_item_mail_template_user_invitation_html_label", "settings_item_mail_template_user_invitation_html_desc")
        .in_category(CONFIG_CATEGORY_MAIL_TEMPLATE)
        .described("HTML template for user invitation emails. Prefer a complete HTML document for best client compatibility");
}

/// Key of [`MAIL_SMTP_HOST`].
pub const MAIL_SMTP_HOST_KEY: &str = MAIL_SMTP_HOST.key();
/// Key of [`MAIL_SMTP_PORT`].
pub const MAIL_SMTP_PORT_KEY: &str = MAIL_SMTP_PORT.key();
/// Key of [`MAIL_SMTP_USERNAME`].
pub const MAIL_SMTP_USERNAME_KEY: &str = MAIL_SMTP_USERNAME.key();
/// Key of [`MAIL_SMTP_PASSWORD`].
pub const MAIL_SMTP_PASSWORD_KEY: &str = MAIL_SMTP_PASSWORD.key();
/// Key of [`MAIL_FROM_ADDRESS`].
pub const MAIL_FROM_ADDRESS_KEY: &str = MAIL_FROM_ADDRESS.key();
/// Key of [`MAIL_FROM_NAME`].
pub const MAIL_FROM_NAME_KEY: &str = MAIL_FROM_NAME.key();
/// Key of [`MAIL_SECURITY`].
pub const MAIL_SECURITY_KEY: &str = MAIL_SECURITY.key();
/// Key of [`MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT`].
pub const MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML`].
pub const MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML_KEY: &str =
    MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML.key();
/// Key of [`MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT`].
pub const MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML`].
pub const MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML_KEY: &str =
    MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML.key();
/// Key of [`MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT`].
pub const MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_PASSWORD_RESET_HTML`].
pub const MAIL_TEMPLATE_PASSWORD_RESET_HTML_KEY: &str = MAIL_TEMPLATE_PASSWORD_RESET_HTML.key();
/// Key of [`MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT`].
pub const MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML`].
pub const MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML_KEY: &str =
    MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML.key();
/// Key of [`MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_SUBJECT`].
pub const MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_HTML`].
pub const MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_HTML_KEY: &str =
    MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_HTML.key();
/// Key of [`MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT`].
pub const MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT_KEY: &str = MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_ADDRESS_TAKEN_HTML`].
pub const MAIL_TEMPLATE_ADDRESS_TAKEN_HTML_KEY: &str = MAIL_TEMPLATE_ADDRESS_TAKEN_HTML.key();
/// Key of [`MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT`].
pub const MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML`].
pub const MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML_KEY: &str =
    MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML.key();
/// Key of [`MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT`].
pub const MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML`].
pub const MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML_KEY: &str =
    MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML.key();
/// Key of [`MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT`].
pub const MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML`].
pub const MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML_KEY: &str =
    MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML.key();
/// Key of [`MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT`].
pub const MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML`].
pub const MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML_KEY: &str =
    MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML.key();
/// Key of [`MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT`].
pub const MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML`].
pub const MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML_KEY: &str = MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML.key();
/// Key of [`MAIL_TEMPLATE_USER_INVITATION_SUBJECT`].
pub const MAIL_TEMPLATE_USER_INVITATION_SUBJECT_KEY: &str =
    MAIL_TEMPLATE_USER_INVITATION_SUBJECT.key();
/// Key of [`MAIL_TEMPLATE_USER_INVITATION_HTML`].
pub const MAIL_TEMPLATE_USER_INVITATION_HTML_KEY: &str = MAIL_TEMPLATE_USER_INVITATION_HTML.key();

/// Builds the outbound SMTP settings from the runtime config's typed cache.
pub fn runtime_mail_settings(runtime_config: &RuntimeConfig) -> MailRuntimeSettings {
    MailRuntimeSettings {
        smtp_host: read_or_default(runtime_config, &MAIL_SMTP_HOST).into_string(),
        smtp_port: read_or_default(runtime_config, &MAIL_SMTP_PORT),
        smtp_username: read_or_default(runtime_config, &MAIL_SMTP_USERNAME),
        smtp_password: read_or_default(runtime_config, &MAIL_SMTP_PASSWORD),
        from_address: read_or_default(runtime_config, &MAIL_FROM_ADDRESS).into_string(),
        from_name: read_or_default(runtime_config, &MAIL_FROM_NAME).into_string(),
        security: if read_or_default(runtime_config, &MAIL_SECURITY).get() {
            MailSecurity::Auto
        } else {
            MailSecurity::Plaintext
        },
    }
}

/// Runtime config key holding the subject template for `code`.
pub fn template_subject_key(code: MailTemplateCode) -> &'static str {
    template_subject_setting(&code).map_or("", |key| key.key())
}

/// Runtime config key holding the HTML body template for `code`.
pub fn template_html_key(code: MailTemplateCode) -> &'static str {
    template_html_setting(&code).map_or("", |key| key.key())
}

fn template_subject_setting(
    code: &MailTemplateCode,
) -> Option<&'static ConfigKey<MailTemplateSubject, Product>> {
    Some(match code.as_str() {
        "register_activation" => &MAIL_TEMPLATE_REGISTER_ACTIVATION_SUBJECT,
        "contact_change_confirmation" => &MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_SUBJECT,
        "password_reset" => &MAIL_TEMPLATE_PASSWORD_RESET_SUBJECT,
        "password_reset_notice" => &MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_SUBJECT,
        "second_factor_removed" => &MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_SUBJECT,
        "address_taken" => &MAIL_TEMPLATE_ADDRESS_TAKEN_SUBJECT,
        "email_address_in_use" => &MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_SUBJECT,
        "contact_change_notice" => &MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_SUBJECT,
        "external_auth_email_verification" => {
            &MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_SUBJECT
        }
        "external_auth_sign_in_method_added" => {
            &MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_SUBJECT
        }
        "login_email_code" => &MAIL_TEMPLATE_LOGIN_EMAIL_CODE_SUBJECT,
        "user_invitation" => &MAIL_TEMPLATE_USER_INVITATION_SUBJECT,
        _ => return None,
    })
}

fn template_html_setting(
    code: &MailTemplateCode,
) -> Option<&'static ConfigKey<MailTemplateBody, Product>> {
    Some(match code.as_str() {
        "register_activation" => &MAIL_TEMPLATE_REGISTER_ACTIVATION_HTML,
        "contact_change_confirmation" => &MAIL_TEMPLATE_CONTACT_CHANGE_CONFIRMATION_HTML,
        "password_reset" => &MAIL_TEMPLATE_PASSWORD_RESET_HTML,
        "password_reset_notice" => &MAIL_TEMPLATE_PASSWORD_RESET_NOTICE_HTML,
        "second_factor_removed" => &MAIL_TEMPLATE_SECOND_FACTOR_REMOVED_HTML,
        "address_taken" => &MAIL_TEMPLATE_ADDRESS_TAKEN_HTML,
        "email_address_in_use" => &MAIL_TEMPLATE_EMAIL_ADDRESS_IN_USE_HTML,
        "contact_change_notice" => &MAIL_TEMPLATE_CONTACT_CHANGE_NOTICE_HTML,
        "external_auth_email_verification" => &MAIL_TEMPLATE_EXTERNAL_AUTH_EMAIL_VERIFICATION_HTML,
        "external_auth_sign_in_method_added" => {
            &MAIL_TEMPLATE_EXTERNAL_AUTH_SIGN_IN_METHOD_ADDED_HTML
        }
        "login_email_code" => &MAIL_TEMPLATE_LOGIN_EMAIL_CODE_HTML,
        "user_invitation" => &MAIL_TEMPLATE_USER_INVITATION_HTML,
        _ => return None,
    })
}

/// Built-in default subject line for `code`, embedded from the bundled
/// template files at compile time.
pub fn default_template_subject(code: MailTemplateCode) -> &'static str {
    default_subject(code.as_str())
}

fn default_subject(code: &str) -> &'static str {
    match code {
        "register_activation" => include_str!("mail_templates/register_activation.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "contact_change_confirmation" => {
            include_str!("mail_templates/contact_change_confirmation.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        "password_reset" => {
            include_str!("mail_templates/password_reset.subject.txt").trim_end_matches(['\r', '\n'])
        }
        "password_reset_notice" => include_str!("mail_templates/password_reset_notice.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "second_factor_removed" => include_str!("mail_templates/second_factor_removed.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "address_taken" => {
            include_str!("mail_templates/address_taken.subject.txt").trim_end_matches(['\r', '\n'])
        }
        "email_address_in_use" => include_str!("mail_templates/email_address_in_use.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "contact_change_notice" => include_str!("mail_templates/contact_change_notice.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "external_auth_email_verification" => {
            include_str!("mail_templates/external_auth_email_verification.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        "external_auth_sign_in_method_added" => {
            include_str!("mail_templates/external_auth_sign_in_method_added.subject.txt")
                .trim_end_matches(['\r', '\n'])
        }
        "login_email_code" => include_str!("mail_templates/login_email_code.subject.txt")
            .trim_end_matches(['\r', '\n']),
        "user_invitation" => include_str!("mail_templates/user_invitation.subject.txt")
            .trim_end_matches(['\r', '\n']),
        _ => "",
    }
}

/// Built-in default HTML body for `code`, embedded from the bundled template
/// files at compile time.
pub fn default_template_html(code: MailTemplateCode) -> &'static str {
    default_html(code.as_str())
}

fn default_html(code: &str) -> &'static str {
    match code {
        "register_activation" => {
            include_str!("mail_templates/register_activation.html").trim_end_matches(['\r', '\n'])
        }
        "contact_change_confirmation" => {
            include_str!("mail_templates/contact_change_confirmation.html")
                .trim_end_matches(['\r', '\n'])
        }
        "password_reset" => {
            include_str!("mail_templates/password_reset.html").trim_end_matches(['\r', '\n'])
        }
        "password_reset_notice" => {
            include_str!("mail_templates/password_reset_notice.html").trim_end_matches(['\r', '\n'])
        }
        "second_factor_removed" => {
            include_str!("mail_templates/second_factor_removed.html").trim_end_matches(['\r', '\n'])
        }
        "address_taken" => {
            include_str!("mail_templates/address_taken.html").trim_end_matches(['\r', '\n'])
        }
        "email_address_in_use" => {
            include_str!("mail_templates/email_address_in_use.html").trim_end_matches(['\r', '\n'])
        }
        "contact_change_notice" => {
            include_str!("mail_templates/contact_change_notice.html").trim_end_matches(['\r', '\n'])
        }
        "external_auth_email_verification" => {
            include_str!("mail_templates/external_auth_email_verification.html")
                .trim_end_matches(['\r', '\n'])
        }
        "external_auth_sign_in_method_added" => {
            include_str!("mail_templates/external_auth_sign_in_method_added.html")
                .trim_end_matches(['\r', '\n'])
        }
        "login_email_code" => {
            include_str!("mail_templates/login_email_code.html").trim_end_matches(['\r', '\n'])
        }
        "user_invitation" => {
            include_str!("mail_templates/user_invitation.html").trim_end_matches(['\r', '\n'])
        }
        _ => "",
    }
}

fn subject_default(code: &'static str) -> MailTemplateSubject {
    MailTemplateSubject::from_static(default_subject(code))
}

fn body_default(code: &'static str) -> MailTemplateBody {
    MailTemplateBody::from_static(default_html(code))
}

fn default_template_subject_register_activation() -> MailTemplateSubject {
    subject_default("register_activation")
}
fn default_template_subject_contact_change_confirmation() -> MailTemplateSubject {
    subject_default("contact_change_confirmation")
}
fn default_template_subject_password_reset() -> MailTemplateSubject {
    subject_default("password_reset")
}
fn default_template_subject_password_reset_notice() -> MailTemplateSubject {
    subject_default("password_reset_notice")
}
fn default_template_subject_second_factor_removed() -> MailTemplateSubject {
    subject_default("second_factor_removed")
}
fn default_template_subject_address_taken() -> MailTemplateSubject {
    subject_default("address_taken")
}
fn default_template_subject_email_address_in_use() -> MailTemplateSubject {
    subject_default("email_address_in_use")
}
fn default_template_subject_contact_change_notice() -> MailTemplateSubject {
    subject_default("contact_change_notice")
}
fn default_template_subject_external_auth_email_verification() -> MailTemplateSubject {
    subject_default("external_auth_email_verification")
}
fn default_template_subject_external_auth_sign_in_method_added() -> MailTemplateSubject {
    subject_default("external_auth_sign_in_method_added")
}
fn default_template_subject_login_email_code() -> MailTemplateSubject {
    subject_default("login_email_code")
}
fn default_template_subject_user_invitation() -> MailTemplateSubject {
    subject_default("user_invitation")
}
fn default_template_html_register_activation() -> MailTemplateBody {
    body_default("register_activation")
}
fn default_template_html_contact_change_confirmation() -> MailTemplateBody {
    body_default("contact_change_confirmation")
}
fn default_template_html_password_reset() -> MailTemplateBody {
    body_default("password_reset")
}
fn default_template_html_password_reset_notice() -> MailTemplateBody {
    body_default("password_reset_notice")
}
fn default_template_html_second_factor_removed() -> MailTemplateBody {
    body_default("second_factor_removed")
}
fn default_template_html_address_taken() -> MailTemplateBody {
    body_default("address_taken")
}
fn default_template_html_email_address_in_use() -> MailTemplateBody {
    body_default("email_address_in_use")
}
fn default_template_html_contact_change_notice() -> MailTemplateBody {
    body_default("contact_change_notice")
}
fn default_template_html_external_auth_email_verification() -> MailTemplateBody {
    body_default("external_auth_email_verification")
}
fn default_template_html_external_auth_sign_in_method_added() -> MailTemplateBody {
    body_default("external_auth_sign_in_method_added")
}
fn default_template_html_login_email_code() -> MailTemplateBody {
    body_default("login_email_code")
}
fn default_template_html_user_invitation() -> MailTemplateBody {
    body_default("user_invitation")
}

/// Effective subject for `code`: the configured template, or the built-in
/// default when the runtime value is missing or blank.
pub fn template_subject(runtime_config: &RuntimeConfig, code: MailTemplateCode) -> String {
    template_subject_setting(&code).map_or_else(String::new, |key| {
        read_or_default(runtime_config, key).as_str().to_string()
    })
}

/// Effective HTML body for `code`: the configured template, or the built-in
/// default when the runtime value is missing or blank.
pub fn template_html(runtime_config: &RuntimeConfig, code: MailTemplateCode) -> String {
    template_html_setting(&code).map_or_else(String::new, |key| {
        read_or_default(runtime_config, key).as_str().to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MAIL_SECURITY, MAIL_SECURITY_KEY, MAIL_SMTP_PORT, MAIL_SMTP_PORT_KEY,
        default_template_subject, runtime_mail_settings, template_html, template_subject,
    };
    use crate::config::RuntimeConfig;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };
    use aster_forge_mail::{MailSecurity, MailTemplateCode};
    use chrono::Utc;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn config_model(key: &str, value: &str) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart: false,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: crate::config::definitions::CONFIG_CATEGORY_MAIL_CONFIG.to_string(),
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
        assert_eq!(settings.security, aster_forge_mail::DEFAULT_MAIL_SECURITY);
    }

    #[test]
    fn runtime_mail_settings_read_typed_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(MAIL_SMTP_PORT_KEY, "465"));
        runtime_config.apply(config_model(MAIL_SECURITY_KEY, "false"));

        let settings = runtime_mail_settings(&runtime_config);

        assert_eq!(settings.smtp_port.get::<u16>(), 465);
        assert_eq!(settings.security, MailSecurity::Plaintext);
        assert!(!settings.security.encrypts());
    }

    #[test]
    fn mail_security_switch_normalizes_boolean_spellings() {
        let enabled = " true "
            .parse::<aster_forge_utils::setting::Switch>()
            .unwrap();
        assert!(enabled.get());
        let disabled = "OFF".parse::<aster_forge_utils::setting::Switch>().unwrap();
        assert!(!disabled.get());
        assert_eq!(MAIL_SMTP_PORT.key(), MAIL_SMTP_PORT_KEY);
        assert_eq!(MAIL_SECURITY.key(), MAIL_SECURITY_KEY);
    }

    #[test]
    fn template_defaults_are_used_when_runtime_config_missing() {
        let runtime_config = RuntimeConfig::new();

        assert_eq!(
            template_subject(
                &runtime_config,
                MailTemplateCode::new("register_activation")
            ),
            default_template_subject(MailTemplateCode::new("register_activation"))
        );
        assert!(
            template_html(
                &runtime_config,
                MailTemplateCode::new("register_activation")
            )
            .starts_with("<!doctype html>")
        );
        assert!(
            template_html(
                &runtime_config,
                MailTemplateCode::new("register_activation")
            )
            .contains("{{verification_url}}")
        );
    }

    #[test]
    fn mail_template_subject_rejects_newlines() {
        assert!(
            "hello\nworld"
                .parse::<aster_forge_mail::MailTemplateSubject>()
                .is_err()
        );
    }

    #[test]
    fn mail_template_body_normalizes_crlf() {
        assert_eq!(
            "line1\r\nline2"
                .parse::<aster_forge_mail::MailTemplateBody>()
                .unwrap()
                .as_str(),
            "line1\nline2"
        );
    }
}
