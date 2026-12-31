//! 配置子模块：`auth_runtime`。

use crate::config::RuntimeConfig;
use crate::config::definitions::{
    CONFIG_CATEGORY_AUTH, CONFIG_CATEGORY_USER_REGISTRATION, Product,
};
use crate::config::settings::read_or_default;
use crate::errors::{AsterError, Result};
use aster_forge_config::system::{ConfigValueLookup, SettingValue};
use aster_forge_utils::setting::{Bounded, Positive, Switch};
use aster_forge_validation::email::policy::EmailPolicyList;

aster_forge_config::define_config_group! {
    /// The runtime settings of this domain.
    pub group Auth: ConfigGroup<Product>;
    /// Allow reason-bound, mandatory-audited administrator workspace inspection and download initialization
    pub const ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED: Switch = ("admin_workspace_content_access_enabled", || Switch::from(false))
        .i18n("settings_item_admin_workspace_content_access_enabled_label", "settings_item_admin_workspace_content_access_enabled_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Allow reason-bound, mandatory-audited administrator workspace inspection and download initialization");
    /// Access token lifetime in seconds
    pub const AUTH_ACCESS_TOKEN_TTL_SECS: Bounded<Positive> = ("auth_access_token_ttl_secs", Bounded::new::<900>)
        .i18n("settings_item_auth_access_token_ttl_secs_label", "settings_item_auth_access_token_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Access token lifetime in seconds");
    /// Refresh token lifetime in seconds
    pub const AUTH_REFRESH_TOKEN_TTL_SECS: Bounded<Positive> = ("auth_refresh_token_ttl_secs", Bounded::new::<604800>)
        .i18n("settings_item_auth_refresh_token_ttl_secs_label", "settings_item_auth_refresh_token_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Refresh token lifetime in seconds");
    /// Registration activation link lifetime in seconds
    pub const AUTH_REGISTER_ACTIVATION_TTL_SECS: Bounded<Positive> = ("auth_register_activation_ttl_secs", Bounded::new::<86400>)
        .i18n("settings_item_auth_register_activation_ttl_secs_label", "settings_item_auth_register_activation_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Registration activation link lifetime in seconds");
    /// Contact change confirmation link lifetime in seconds
    pub const AUTH_CONTACT_CHANGE_TTL_SECS: Bounded<Positive> = ("auth_contact_change_ttl_secs", Bounded::new::<86400>)
        .i18n("settings_item_auth_contact_change_ttl_secs_label", "settings_item_auth_contact_change_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Contact change confirmation link lifetime in seconds");
    /// Password reset link lifetime in seconds
    pub const AUTH_PASSWORD_RESET_TTL_SECS: Bounded<Positive> = ("auth_password_reset_ttl_secs", Bounded::new::<3600>)
        .i18n("settings_item_auth_password_reset_ttl_secs_label", "settings_item_auth_password_reset_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Password reset link lifetime in seconds");
    /// Admin-created user invitation link lifetime in seconds
    pub const AUTH_USER_INVITATION_TTL_SECS: Bounded<Positive> = ("auth_user_invitation_ttl_secs", Bounded::new::<259200>)
        .i18n("settings_item_auth_user_invitation_ttl_secs_label", "settings_item_auth_user_invitation_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Admin-created user invitation link lifetime in seconds");
    /// Minimum cooldown between verification email resends in seconds
    pub const AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS: Bounded<Positive> = ("auth_contact_verification_resend_cooldown_secs", Bounded::new::<60>)
        .i18n("settings_item_auth_contact_verification_resend_cooldown_secs_label", "settings_item_auth_contact_verification_resend_cooldown_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Minimum cooldown between verification email resends in seconds");
    /// Allow verified-email users to complete MFA with a one-time email code when mail is configured
    pub const AUTH_EMAIL_CODE_LOGIN_ENABLED: Switch = ("auth_email_code_login_enabled", || Switch::from(false))
        .i18n("settings_item_auth_email_code_login_enabled_label", "settings_item_auth_email_code_login_enabled_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Allow verified-email users to complete MFA with a one-time email code when mail is configured").validated_with(validate_email_code_mail_settings);
    /// Allow users with TOTP MFA to use email code MFA as a fallback method
    pub const AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK: Switch = ("auth_email_code_login_allow_totp_fallback", || Switch::from(false))
        .i18n("settings_item_auth_email_code_login_allow_totp_fallback_label", "settings_item_auth_email_code_login_allow_totp_fallback_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Allow users with TOTP MFA to use email code MFA as a fallback method");
    /// Maximum email MFA login code lifetime in seconds; actual lifetime is capped by the remaining MFA challenge time
    pub const AUTH_EMAIL_CODE_LOGIN_TTL_SECS: Bounded<Positive> = ("auth_email_code_login_ttl_secs", Bounded::new::<600>)
        .i18n("settings_item_auth_email_code_login_ttl_secs_label", "settings_item_auth_email_code_login_ttl_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Maximum email MFA login code lifetime in seconds; actual lifetime is capped by the remaining MFA challenge time");
    /// Minimum cooldown between email MFA login code sends in seconds
    pub const AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS: Bounded<Positive> = ("auth_email_code_login_resend_cooldown_secs", Bounded::new::<60>)
        .i18n("settings_item_auth_email_code_login_resend_cooldown_secs_label", "settings_item_auth_email_code_login_resend_cooldown_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Minimum cooldown between email MFA login code sends in seconds");
    /// Minimum cooldown between password reset email requests for the same user in seconds
    pub const AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS: Bounded<Positive> = ("auth_password_reset_request_cooldown_secs", Bounded::new::<60>)
        .i18n("settings_item_auth_password_reset_request_cooldown_secs_label", "settings_item_auth_password_reset_request_cooldown_secs_desc")
        .in_category(CONFIG_CATEGORY_AUTH)
        .described("Minimum cooldown between password reset email requests for the same user in seconds");
    /// Whether new users can self-register from the public auth flow
    pub const AUTH_ALLOW_USER_REGISTRATION: Switch = ("auth_allow_user_registration", || Switch::from(true))
        .i18n("settings_item_auth_allow_user_registration_label", "settings_item_auth_allow_user_registration_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Whether new users can self-register from the public auth flow");
    /// Whether newly registered users must activate their account by email before signing in
    pub const AUTH_REGISTER_ACTIVATION_ENABLED: Switch = ("auth_register_activation_enabled", || Switch::from(true))
        .i18n("settings_item_auth_register_activation_enabled_label", "settings_item_auth_register_activation_enabled_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Whether newly registered users must activate their account by email before signing in");
    /// Require an account created by an external sign-in provider to set a local password at its first sign-in; off by default, so external accounts may stay passwordless
    pub const AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED: Switch = ("auth_external_first_password_required", || Switch::from(false))
        .i18n("settings_item_auth_external_first_password_required_label", "settings_item_auth_external_first_password_required_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Require an account created by an external sign-in provider to set a local password at its first sign-in; off by default, so external accounts may stay passwordless");
    /// Allowed local-account email addresses and exact ASCII domains. Empty means no allowlist restriction. Applies to local registration and local email changes only. Internationalized domains must be entered in punycode form
    pub const AUTH_LOCAL_EMAIL_ALLOWLIST: EmailPolicyList = ("auth_local_email_allowlist", EmailPolicyList::default)
        .i18n("settings_item_auth_local_email_allowlist_label", "settings_item_auth_local_email_allowlist_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Allowed local-account email addresses and exact ASCII domains. Empty means no allowlist restriction. Applies to local registration and local email changes only. Internationalized domains must be entered in punycode form");
    /// Blocked local-account email addresses and exact ASCII domains. Blocklist wins over allowlist. Applies to local registration and local email changes only. Internationalized domains must be entered in punycode form
    pub const AUTH_LOCAL_EMAIL_BLOCKLIST: EmailPolicyList = ("auth_local_email_blocklist", EmailPolicyList::default)
        .i18n("settings_item_auth_local_email_blocklist_label", "settings_item_auth_local_email_blocklist_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Blocked local-account email addresses and exact ASCII domains. Blocklist wins over allowlist. Applies to local registration and local email changes only. Internationalized domains must be entered in punycode form");
    /// Allow users to sign in with already registered passkeys; disabling this keeps credentials but blocks passkey login
    pub const AUTH_PASSKEY_LOGIN_ENABLED: Switch = ("auth_passkey_login_enabled", || Switch::from(true))
        .i18n("settings_item_auth_passkey_login_enabled_label", "settings_item_auth_passkey_login_enabled_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Allow users to sign in with already registered passkeys; disabling this keeps credentials but blocks passkey login");
    /// Allow users to sign in with a local password
    pub const AUTH_PASSWORD_LOGIN_ENABLED: Switch = ("auth_password_login_enabled", || Switch::from(true))
        .i18n("settings_item_auth_password_login_enabled_label", "settings_item_auth_password_login_enabled_desc")
        .in_category(CONFIG_CATEGORY_USER_REGISTRATION)
        .described("Allow users to sign in with a local password");
}

/// Key of [`ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED`].
pub const ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED_KEY: &str =
    ADMIN_WORKSPACE_CONTENT_ACCESS_ENABLED.key();
/// Key of [`AUTH_ACCESS_TOKEN_TTL_SECS`].
pub const AUTH_ACCESS_TOKEN_TTL_SECS_KEY: &str = AUTH_ACCESS_TOKEN_TTL_SECS.key();
/// Key of [`AUTH_REFRESH_TOKEN_TTL_SECS`].
pub const AUTH_REFRESH_TOKEN_TTL_SECS_KEY: &str = AUTH_REFRESH_TOKEN_TTL_SECS.key();
/// Key of [`AUTH_REGISTER_ACTIVATION_TTL_SECS`].
pub const AUTH_REGISTER_ACTIVATION_TTL_SECS_KEY: &str = AUTH_REGISTER_ACTIVATION_TTL_SECS.key();
/// Key of [`AUTH_CONTACT_CHANGE_TTL_SECS`].
pub const AUTH_CONTACT_CHANGE_TTL_SECS_KEY: &str = AUTH_CONTACT_CHANGE_TTL_SECS.key();
/// Key of [`AUTH_PASSWORD_RESET_TTL_SECS`].
pub const AUTH_PASSWORD_RESET_TTL_SECS_KEY: &str = AUTH_PASSWORD_RESET_TTL_SECS.key();
/// Key of [`AUTH_USER_INVITATION_TTL_SECS`].
pub const AUTH_USER_INVITATION_TTL_SECS_KEY: &str = AUTH_USER_INVITATION_TTL_SECS.key();
/// Key of [`AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS`].
pub const AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS_KEY: &str =
    AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS.key();
/// Key of [`AUTH_EMAIL_CODE_LOGIN_ENABLED`].
pub const AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY: &str = AUTH_EMAIL_CODE_LOGIN_ENABLED.key();
/// Key of [`AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK`].
pub const AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY: &str =
    AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK.key();
/// Key of [`AUTH_EMAIL_CODE_LOGIN_TTL_SECS`].
pub const AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY: &str = AUTH_EMAIL_CODE_LOGIN_TTL_SECS.key();
/// Key of [`AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS`].
pub const AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS_KEY: &str =
    AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS.key();
/// Key of [`AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS`].
pub const AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS_KEY: &str =
    AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS.key();
/// Key of [`AUTH_ALLOW_USER_REGISTRATION`].
pub const AUTH_ALLOW_USER_REGISTRATION_KEY: &str = AUTH_ALLOW_USER_REGISTRATION.key();
/// Key of [`AUTH_REGISTER_ACTIVATION_ENABLED`].
pub const AUTH_REGISTER_ACTIVATION_ENABLED_KEY: &str = AUTH_REGISTER_ACTIVATION_ENABLED.key();
/// Key of [`AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED`].
pub const AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY: &str =
    AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED.key();
/// Key of [`AUTH_LOCAL_EMAIL_ALLOWLIST`].
pub const AUTH_LOCAL_EMAIL_ALLOWLIST_KEY: &str = AUTH_LOCAL_EMAIL_ALLOWLIST.key();
/// Key of [`AUTH_LOCAL_EMAIL_BLOCKLIST`].
pub const AUTH_LOCAL_EMAIL_BLOCKLIST_KEY: &str = AUTH_LOCAL_EMAIL_BLOCKLIST.key();
/// Key of [`AUTH_PASSKEY_LOGIN_ENABLED`].
pub const AUTH_PASSKEY_LOGIN_ENABLED_KEY: &str = AUTH_PASSKEY_LOGIN_ENABLED.key();
/// Key of [`AUTH_PASSWORD_LOGIN_ENABLED`].
pub const AUTH_PASSWORD_LOGIN_ENABLED_KEY: &str = AUTH_PASSWORD_LOGIN_ENABLED.key();

/// Default for `auth_allow_user_registration`: public registration is open.
pub const DEFAULT_AUTH_ALLOW_USER_REGISTRATION: bool = true;
/// Default for `auth_register_activation_enabled`: email activation is required.
pub const DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED: bool = true;
/// Default for `auth_external_first_password_required`: external accounts may stay
/// passwordless.
pub const DEFAULT_AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED: bool = false;
/// Default access token TTL in seconds (15 minutes).
pub const DEFAULT_AUTH_ACCESS_TOKEN_TTL_SECS: u64 = 900;
/// Default refresh token TTL in seconds (7 days).
pub const DEFAULT_AUTH_REFRESH_TOKEN_TTL_SECS: u64 = 604800;
/// Default register-activation link TTL in seconds (24 hours).
pub const DEFAULT_AUTH_REGISTER_ACTIVATION_TTL_SECS: u64 = 86_400;
/// Default contact (email) change confirmation link TTL in seconds (24 hours).
pub const DEFAULT_AUTH_CONTACT_CHANGE_TTL_SECS: u64 = 86_400;
/// Default password reset link TTL in seconds (1 hour).
pub const DEFAULT_AUTH_PASSWORD_RESET_TTL_SECS: u64 = 3_600;
/// Default user invitation link TTL in seconds (72 hours).
pub const DEFAULT_AUTH_USER_INVITATION_TTL_SECS: u64 = 72 * 60 * 60;
/// Default resend cooldown for contact-verification codes, in seconds.
pub const DEFAULT_AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS: u64 = 60;
/// Default cooldown between password reset request attempts, in seconds.
pub const DEFAULT_AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS: u64 = 60;
/// Default for `auth_email_code_login_enabled`: email-code login is off.
pub const DEFAULT_AUTH_EMAIL_CODE_LOGIN_ENABLED: bool = false;
/// Default for `auth_passkey_login_enabled`: passkey login is on.
pub const DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED: bool = true;
/// Default for `auth_password_login_enabled`: password login is on.
pub const DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED: bool = true;
/// Default for allowing TOTP as a fallback during email-code login: disabled.
pub const DEFAULT_AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK: bool = false;
/// Default email login code TTL in seconds (10 minutes).
pub const DEFAULT_AUTH_EMAIL_CODE_LOGIN_TTL_SECS: u64 = 600;
/// Default resend cooldown for email login codes, in seconds.
pub const DEFAULT_AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS: u64 = 60;

/// Snapshot of the runtime auth policy read once per request scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeAuthPolicy {
    /// Whether self-service user registration is allowed at all.
    pub allow_user_registration: bool,
    /// Whether passkey (WebAuthn) login is enabled.
    pub passkey_login_enabled: bool,
    /// Whether password login is enabled.
    pub password_login_enabled: bool,
    /// Whether new accounts must confirm their email before activation.
    pub register_activation_enabled: bool,
    /// Whether an account created by an external provider must set a local password at
    /// its first sign-in.
    pub external_first_password_required: bool,
    /// Access token TTL in seconds; strictly positive.
    pub access_token_ttl_secs: u64,
    /// Refresh token TTL in seconds; strictly positive.
    pub refresh_token_ttl_secs: u64,
}

/// TTLs and cooldowns for email verification flows, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeContactVerificationPolicy {
    /// Validity window of register-activation links.
    pub register_activation_ttl_secs: u64,
    /// Validity window of email-change confirmation links.
    pub contact_change_ttl_secs: u64,
    /// Minimum wait before resending a contact-verification code.
    pub resend_cooldown_secs: u64,
    /// Validity window of password reset links.
    pub password_reset_ttl_secs: u64,
    /// Minimum wait between password reset request attempts.
    pub password_reset_request_cooldown_secs: u64,
}

/// Runtime policy for email-code login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeEmailCodeLoginPolicy {
    /// Whether email-code login is enabled at all.
    pub enabled: bool,
    /// Whether a user with TOTP configured may fall back to it instead.
    pub allow_totp_fallback: bool,
    /// Login code validity window in seconds; strictly positive.
    pub ttl_secs: u64,
    /// Minimum wait before resending a login code, in seconds.
    pub resend_cooldown_secs: u64,
}

impl RuntimeAuthPolicy {
    /// Reads the auth policy from the runtime config's typed cache.
    pub fn from_runtime_config(runtime_config: &RuntimeConfig) -> Self {
        Self {
            allow_user_registration: read_or_default(runtime_config, &AUTH_ALLOW_USER_REGISTRATION)
                .get(),
            register_activation_enabled: read_or_default(
                runtime_config,
                &AUTH_REGISTER_ACTIVATION_ENABLED,
            )
            .get(),
            external_first_password_required: read_or_default(
                runtime_config,
                &AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED,
            )
            .get(),
            passkey_login_enabled: read_or_default(runtime_config, &AUTH_PASSKEY_LOGIN_ENABLED)
                .get(),
            password_login_enabled: read_or_default(runtime_config, &AUTH_PASSWORD_LOGIN_ENABLED)
                .get(),
            access_token_ttl_secs: read_or_default(runtime_config, &AUTH_ACCESS_TOKEN_TTL_SECS)
                .get::<u64>(),
            refresh_token_ttl_secs: read_or_default(runtime_config, &AUTH_REFRESH_TOKEN_TTL_SECS)
                .get::<u64>(),
        }
    }

    /// Whether anonymous visitors can self-register: registration must be
    /// allowed and password login must be available to complete it.
    pub fn public_registration_enabled(self) -> bool {
        self.allow_user_registration && self.password_login_enabled
    }
}

impl RuntimeContactVerificationPolicy {
    /// Reads the verification TTLs from the runtime config's typed cache.
    pub fn from_runtime_config(runtime_config: &RuntimeConfig) -> Self {
        Self {
            register_activation_ttl_secs: read_or_default(
                runtime_config,
                &AUTH_REGISTER_ACTIVATION_TTL_SECS,
            )
            .get::<u64>(),
            contact_change_ttl_secs: read_or_default(runtime_config, &AUTH_CONTACT_CHANGE_TTL_SECS)
                .get::<u64>(),
            resend_cooldown_secs: read_or_default(
                runtime_config,
                &AUTH_CONTACT_VERIFICATION_RESEND_COOLDOWN_SECS,
            )
            .get::<u64>(),
            password_reset_ttl_secs: read_or_default(runtime_config, &AUTH_PASSWORD_RESET_TTL_SECS)
                .get::<u64>(),
            password_reset_request_cooldown_secs: read_or_default(
                runtime_config,
                &AUTH_PASSWORD_RESET_REQUEST_COOLDOWN_SECS,
            )
            .get::<u64>(),
        }
    }
}

impl RuntimeEmailCodeLoginPolicy {
    /// Reads the email-code login policy from the runtime config's typed cache.
    pub fn from_runtime_config(runtime_config: &RuntimeConfig) -> Self {
        Self {
            enabled: read_or_default(runtime_config, &AUTH_EMAIL_CODE_LOGIN_ENABLED).get(),
            allow_totp_fallback: read_or_default(
                runtime_config,
                &AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK,
            )
            .get(),
            ttl_secs: read_or_default(runtime_config, &AUTH_EMAIL_CODE_LOGIN_TTL_SECS).get::<u64>(),
            resend_cooldown_secs: read_or_default(
                runtime_config,
                &AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS,
            )
            .get::<u64>(),
        }
    }
}

/// Normalizes the `auth_allow_user_registration` value to `"true"`/`"false"`.
pub fn normalize_allow_user_registration_config_value(value: &str) -> Result<String> {
    normalize_switch_config_value(AUTH_ALLOW_USER_REGISTRATION_KEY, value)
}

/// Normalizes the `auth_register_activation_enabled` value to `"true"`/`"false"`.
pub fn normalize_register_activation_enabled_config_value(value: &str) -> Result<String> {
    normalize_switch_config_value(AUTH_REGISTER_ACTIVATION_ENABLED_KEY, value)
}

/// Normalizes a boolean email-code login value (identified by `key`) to
/// `"true"`/`"false"`.
pub fn normalize_email_code_login_bool_config_value(key: &str, value: &str) -> Result<String> {
    normalize_switch_config_value(key, value)
}

fn normalize_switch_config_value(key: &str, value: &str) -> Result<String> {
    value
        .parse::<Switch>()
        .map(|value| value.get().to_string())
        .map_err(|error| AsterError::validation_error(format!("{key}: {error}")))
}

/// Validates a token/config TTL value for `key` as a strictly positive integer
/// and returns its canonical decimal form.
pub fn normalize_token_ttl_config_value(key: &str, value: &str) -> Result<String> {
    value
        .parse::<Bounded<Positive>>()
        .map(|ttl| ttl.to_string())
        .map_err(|error| AsterError::validation_error(format!("{key}: {error}")))
}

/// User invitation link TTL in seconds, read from the runtime config with the
/// module default applied for missing or invalid values.
pub fn user_invitation_ttl_secs(runtime_config: &RuntimeConfig) -> u64 {
    read_or_default(runtime_config, &AUTH_USER_INVITATION_TTL_SECS).get::<u64>()
}

pub(crate) fn parse_bool_str(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Cross-key write check of `auth_email_code_login_enabled`: turning it on needs complete SMTP
/// mail delivery settings.
pub fn validate_email_code_mail_settings(
    lookup: &dyn ConfigValueLookup<Product>,
    key: &str,
    normalized_value: &str,
) -> aster_forge_config::Result<()> {
    let enabled = normalized_value
        .parse::<Switch>()
        .map_err(|_| {
            aster_forge_config::ConfigCoreError::invalid_value_of(
                key,
                aster_forge_config::ConfigValueProblem::NotBoolean,
            )
        })?
        .get();
    if !enabled {
        return Ok(());
    }

    let settings = aster_forge_mail::MailRuntimeSettings {
        smtp_host: read_sibling(lookup, &crate::config::mail::MAIL_SMTP_HOST)?.into_string(),
        smtp_port: read_sibling(lookup, &crate::config::mail::MAIL_SMTP_PORT)?,
        smtp_username: read_sibling(lookup, &crate::config::mail::MAIL_SMTP_USERNAME)?,
        smtp_password: read_sibling(lookup, &crate::config::mail::MAIL_SMTP_PASSWORD)?,
        from_address: read_sibling(lookup, &crate::config::mail::MAIL_FROM_ADDRESS)?.into_string(),
        from_name: read_sibling(lookup, &crate::config::mail::MAIL_FROM_NAME)?.into_string(),
        security: if read_sibling(lookup, &crate::config::mail::MAIL_SECURITY)?.get() {
            aster_forge_mail::MailSecurity::Auto
        } else {
            aster_forge_mail::MailSecurity::Plaintext
        },
    };
    if settings.is_ready_for_delivery() {
        Ok(())
    } else {
        Err(aster_forge_config::ConfigCoreError::rejected_value(
            key,
            MailSettingsIncomplete {
                missing: "complete SMTP mail configuration",
            },
        ))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("requires {missing}")]
struct MailSettingsIncomplete {
    missing: &'static str,
}

fn read_sibling<T: SettingValue>(
    lookup: &dyn ConfigValueLookup<Product>,
    key: &aster_forge_config::system::ConfigKey<T, Product>,
) -> aster_forge_config::Result<T> {
    key.read(lookup)
        .map_err(aster_forge_config::ConfigCoreError::from)
}

#[cfg(test)]
mod tests {
    use super::{
        AUTH_ACCESS_TOKEN_TTL_SECS_KEY, AUTH_ALLOW_USER_REGISTRATION_KEY,
        AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
        AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS_KEY, AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY,
        AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY, AUTH_PASSKEY_LOGIN_ENABLED_KEY,
        AUTH_PASSWORD_LOGIN_ENABLED_KEY, AUTH_REFRESH_TOKEN_TTL_SECS_KEY,
        AUTH_REGISTER_ACTIVATION_ENABLED_KEY, DEFAULT_AUTH_ACCESS_TOKEN_TTL_SECS,
        DEFAULT_AUTH_ALLOW_USER_REGISTRATION, DEFAULT_AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK,
        DEFAULT_AUTH_EMAIL_CODE_LOGIN_ENABLED, DEFAULT_AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS,
        DEFAULT_AUTH_EMAIL_CODE_LOGIN_TTL_SECS, DEFAULT_AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED,
        DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED, DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED,
        DEFAULT_AUTH_REFRESH_TOKEN_TTL_SECS, DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED,
        DEFAULT_AUTH_USER_INVITATION_TTL_SECS, RuntimeAuthPolicy, RuntimeEmailCodeLoginPolicy,
        normalize_email_code_login_bool_config_value, normalize_token_ttl_config_value,
        user_invitation_ttl_secs,
    };
    use crate::config::RuntimeConfig;
    use crate::config::definitions::AUTH_USER_INVITATION_TTL_SECS_KEY;
    use crate::config::definitions::CONFIG_CATEGORY_AUTH;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };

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
            category: CONFIG_CATEGORY_AUTH.to_string(),
            description: "test".to_string(),
            updated_at: crate::test_support::test_now(),
            updated_by: None,
        }
    }

    #[test]
    fn runtime_auth_policy_uses_defaults_when_config_is_missing() {
        let runtime_config = RuntimeConfig::new();
        let policy = RuntimeAuthPolicy::from_runtime_config(&runtime_config);

        assert_eq!(
            policy.allow_user_registration,
            DEFAULT_AUTH_ALLOW_USER_REGISTRATION
        );
        assert_eq!(
            policy.register_activation_enabled,
            DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED
        );
        assert_eq!(
            policy.external_first_password_required,
            DEFAULT_AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED
        );
        assert_eq!(
            policy.passkey_login_enabled,
            DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED
        );
        assert_eq!(
            policy.password_login_enabled,
            DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED
        );
        assert_eq!(
            policy.access_token_ttl_secs,
            DEFAULT_AUTH_ACCESS_TOKEN_TTL_SECS
        );
        assert_eq!(
            policy.refresh_token_ttl_secs,
            DEFAULT_AUTH_REFRESH_TOKEN_TTL_SECS
        );
    }

    #[test]
    fn runtime_auth_policy_reads_runtime_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(AUTH_ALLOW_USER_REGISTRATION_KEY, "false"));
        runtime_config.apply(config_model(AUTH_REGISTER_ACTIVATION_ENABLED_KEY, "false"));
        runtime_config.apply(config_model(
            AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY,
            "true",
        ));
        runtime_config.apply(config_model(AUTH_PASSKEY_LOGIN_ENABLED_KEY, "false"));
        runtime_config.apply(config_model(AUTH_PASSWORD_LOGIN_ENABLED_KEY, "false"));
        runtime_config.apply(config_model(AUTH_ACCESS_TOKEN_TTL_SECS_KEY, "120"));
        runtime_config.apply(config_model(AUTH_REFRESH_TOKEN_TTL_SECS_KEY, "3600"));

        let policy = RuntimeAuthPolicy::from_runtime_config(&runtime_config);

        assert!(!policy.allow_user_registration);
        assert!(!policy.register_activation_enabled);
        assert!(policy.external_first_password_required);
        assert!(!policy.passkey_login_enabled);
        assert!(!policy.password_login_enabled);
        assert_eq!(policy.access_token_ttl_secs, 120);
        assert_eq!(policy.refresh_token_ttl_secs, 3600);
    }

    #[test]
    fn runtime_auth_policy_rejects_invalid_bool_values_to_defaults() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(AUTH_ALLOW_USER_REGISTRATION_KEY, "unknown"));
        runtime_config.apply(config_model(
            AUTH_REGISTER_ACTIVATION_ENABLED_KEY,
            "sometimes",
        ));
        runtime_config.apply(config_model(
            AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED_KEY,
            "maybe",
        ));
        runtime_config.apply(config_model(AUTH_PASSKEY_LOGIN_ENABLED_KEY, "maybe"));
        runtime_config.apply(config_model(AUTH_PASSWORD_LOGIN_ENABLED_KEY, "maybe"));

        let policy = RuntimeAuthPolicy::from_runtime_config(&runtime_config);

        assert_eq!(
            policy.allow_user_registration,
            DEFAULT_AUTH_ALLOW_USER_REGISTRATION
        );
        assert_eq!(
            policy.register_activation_enabled,
            DEFAULT_AUTH_REGISTER_ACTIVATION_ENABLED
        );
        assert_eq!(
            policy.external_first_password_required,
            DEFAULT_AUTH_EXTERNAL_FIRST_PASSWORD_REQUIRED
        );
        assert_eq!(
            policy.passkey_login_enabled,
            DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED
        );
        assert_eq!(
            policy.password_login_enabled,
            DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED
        );
    }

    #[test]
    fn public_registration_requires_password_login() {
        let mut policy = RuntimeAuthPolicy::from_runtime_config(&RuntimeConfig::new());
        assert!(policy.public_registration_enabled());
        policy.password_login_enabled = false;
        assert!(!policy.public_registration_enabled());
        policy.password_login_enabled = true;
        policy.allow_user_registration = false;
        assert!(!policy.public_registration_enabled());
    }

    #[test]
    fn runtime_email_code_login_policy_uses_safe_defaults() {
        let runtime_config = RuntimeConfig::new();
        let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(&runtime_config);

        assert_eq!(policy.enabled, DEFAULT_AUTH_EMAIL_CODE_LOGIN_ENABLED);
        assert_eq!(
            policy.allow_totp_fallback,
            DEFAULT_AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK
        );
        assert_eq!(policy.ttl_secs, DEFAULT_AUTH_EMAIL_CODE_LOGIN_TTL_SECS);
        assert_eq!(
            policy.resend_cooldown_secs,
            DEFAULT_AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS
        );
    }

    #[test]
    fn runtime_email_code_login_policy_reads_valid_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "on"));
        runtime_config.apply(config_model(
            AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
            "1",
        ));
        runtime_config.apply(config_model(AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY, "1"));
        runtime_config.apply(config_model(
            AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS_KEY,
            "60",
        ));

        let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(&runtime_config);

        assert!(policy.enabled);
        assert!(policy.allow_totp_fallback);
        assert_eq!(policy.ttl_secs, 1);
        assert_eq!(policy.resend_cooldown_secs, 60);
    }

    #[test]
    fn runtime_email_code_login_policy_rejects_invalid_values_to_defaults() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(config_model(AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "maybe"));
        runtime_config.apply(config_model(
            AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
            "perhaps",
        ));
        runtime_config.apply(config_model(AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY, "0"));
        runtime_config.apply(config_model(
            AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS_KEY,
            "not-a-number",
        ));

        let policy = RuntimeEmailCodeLoginPolicy::from_runtime_config(&runtime_config);

        assert!(!policy.enabled);
        assert!(!policy.allow_totp_fallback);
        assert_eq!(policy.ttl_secs, DEFAULT_AUTH_EMAIL_CODE_LOGIN_TTL_SECS);
        assert_eq!(
            policy.resend_cooldown_secs,
            DEFAULT_AUTH_EMAIL_CODE_LOGIN_RESEND_COOLDOWN_SECS
        );
    }

    #[test]
    fn runtime_email_code_login_normalizers_enforce_boolean_and_positive_ttl() {
        assert_eq!(
            normalize_email_code_login_bool_config_value(AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "yes")
                .unwrap(),
            "true"
        );
        assert_eq!(
            normalize_email_code_login_bool_config_value(
                AUTH_EMAIL_CODE_LOGIN_ALLOW_TOTP_FALLBACK_KEY,
                "off"
            )
            .unwrap(),
            "false"
        );
        assert!(
            normalize_email_code_login_bool_config_value(
                AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
                "sometimes"
            )
            .is_err()
        );
        assert_eq!(
            normalize_token_ttl_config_value(AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY, "60").unwrap(),
            "60"
        );
        assert!(normalize_token_ttl_config_value(AUTH_EMAIL_CODE_LOGIN_TTL_SECS_KEY, "0").is_err());
    }

    #[test]
    fn user_invitation_ttl_reader_uses_runtime_value_and_default() {
        let runtime_config = RuntimeConfig::new();
        assert_eq!(
            user_invitation_ttl_secs(&runtime_config),
            DEFAULT_AUTH_USER_INVITATION_TTL_SECS
        );

        runtime_config.apply(config_model(AUTH_USER_INVITATION_TTL_SECS_KEY, "3600"));
        assert_eq!(user_invitation_ttl_secs(&runtime_config), 3600);

        runtime_config.apply(config_model(AUTH_USER_INVITATION_TTL_SECS_KEY, "0"));
        assert_eq!(
            user_invitation_ttl_secs(&runtime_config),
            DEFAULT_AUTH_USER_INVITATION_TTL_SECS
        );
    }

    #[test]
    fn mail_setting_validator_keeps_keys_and_redacts_values() {
        use super::validate_email_code_mail_settings;
        use aster_forge_config::ConfigCoreError;
        use aster_forge_config::ConfigValueProblem;
        use aster_forge_config::system::SyncConfigSnapshot;

        let empty = SyncConfigSnapshot::<super::Product>::from_configs(Vec::new());
        let error =
            validate_email_code_mail_settings(&empty, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "maybe")
                .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::InvalidValue {
                    key,
                    problem: ConfigValueProblem::NotBoolean,
                } if key == AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY
            ),
            "{error:?}"
        );
        assert!(
            validate_email_code_mail_settings(&empty, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "false")
                .is_ok()
        );

        let invalid_port = SyncConfigSnapshot::<super::Product>::from_configs(vec![config_model(
            "mail_smtp_port",
            "secret-port-value",
        )]);
        let error = validate_email_code_mail_settings(
            &invalid_port,
            AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
            "true",
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::InvalidTypedValue { key, .. } if key == "mail_smtp_port"
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("secret-port-value"));
        let source = std::error::Error::source(&error).expect("the parse error is the source");
        assert!(!source.to_string().contains("secret-port-value"));

        let error =
            validate_email_code_mail_settings(&empty, AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY, "true")
                .unwrap_err();
        assert!(
            matches!(
                &error,
                ConfigCoreError::RejectedValue { key, .. }
                    if key == AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY
            ),
            "{error:?}"
        );
    }
}
