//! `auth` API DTO 定义。

use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::{IntoParams, ToSchema};

use crate::errors::{AsterError, Result};
use crate::services::user::account::{MeResponseField, MeResponseFields, UserInfo};

/// Registration request for new users.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct RegisterReq {
    /// Desired username for the new account.
    pub username: String,
    /// Email address that receives the activation email.
    pub email: String,
    /// Account password in plaintext; stored server-side only as a hash.
    pub password: String,
}

/// Response body of a successful registration.
///
/// With activation on, an address that already belongs to another account answers exactly
/// like a free one awaiting activation: both return the pending shape with no account details.
#[derive(Serialize)]
#[serde(untagged)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[expect(
    clippy::large_enum_variant,
    reason = "a wire response that is either the created user or the small pending shape; boxing would only add an allocation while serializing"
)]
pub enum RegisterResp {
    /// The account was created and can sign in (activation disabled).
    Account(UserInfo),
    /// The account awaits activation, or the address belongs to another account whose owner
    /// received a notice.
    Pending(PendingRegistrationResp),
}

/// Registration response for an account awaiting activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PendingRegistrationResp {
    /// Whether the current email address has been verified: always `false` here.
    pub email_verified: bool,
    /// Whether the account must activate through its emailed link before signing in.
    pub requires_activation: bool,
}

/// Accept a user invitation by choosing account credentials.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AcceptUserInvitationReq {
    /// Username to claim for the invited account.
    pub username: String,
    /// Account password in plaintext; stored server-side only as a hash.
    pub password: String,
}

/// Resend registration activation email.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ResendRegisterActivationReq {
    /// Username or email address of the pending registration.
    pub identifier: String,
}

/// Response for the `/auth/check` endpoint.
#[derive(serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct CheckResp {
    /// Current phase of the initial system setup.
    pub setup_state: crate::services::system_setup::SystemSetupState,
    /// Whether any user account already exists.
    pub has_users: bool,
    /// Whether open registration is currently allowed.
    pub allow_user_registration: bool,
    /// Whether password-less passkey login is enabled.
    pub passkey_login_enabled: bool,
    /// Whether password-based login is enabled.
    pub password_login_enabled: bool,
    /// The CSRF cookie name the browser must read for `X-CSRF-Token` on this origin.
    pub csrf_cookie_name: String,
}

/// Initial system setup (first admin account).
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct SetupReq {
    /// Username for the first administrator account.
    pub username: String,
    /// Email address for the first administrator account.
    pub email: String,
    /// Account password in plaintext; stored server-side only as a hash.
    pub password: String,
}

/// Standard login credentials.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct LoginReq {
    /// Username or email address; values containing `@` are treated as email.
    pub identifier: String,
    /// Account password in plaintext.
    pub password: String,
}

/// Activate a self-registered account with its emailed link token and password.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ActivateAccountReq {
    /// One-time activation token from the emailed link.
    pub token: String,
    /// Account password chosen at registration, proving the owner.
    pub password: String,
}

/// Confirm a pending email change with the token from the confirmation email.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ConfirmEmailChangeReq {
    /// One-time token from the confirmation email.
    pub token: String,
}

/// What confirming an email change did.
#[derive(serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum EmailChangeConfirmed {
    /// The account has the new address, proven.
    Changed,
    /// The link proved the account's own address, unchanged.
    Proven,
    /// The new address was taken by another account meanwhile.
    ChooseAnother,
}

/// Response body for token issuance (login / refresh / password change).
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AuthTokenResp {
    /// Access token lifetime in seconds.
    pub expires_in: u64,
    /// Whether the session is full or restricted to a step it must finish first.
    pub status: crate::services::auth::local::AuthTokenStatus,
    /// Access token for a Bearer client (never set for browser cookie sessions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// Refresh token for a Bearer client (never set for browser cookie sessions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

/// Login outcome for the password login endpoint, tagged by `status`.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginResponse {
    /// Credentials accepted and a session was issued.
    Authenticated {
        /// Access token lifetime in seconds.
        expires_in: u64,
        /// Access token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        access_token: Option<String>,
        /// Refresh token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
    },
    /// Credentials accepted, but the account must set a new password first;
    /// the issued session is restricted to the password-change flow.
    PasswordChangeRequired {
        /// Access token lifetime in seconds.
        expires_in: u64,
        /// Access token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        access_token: Option<String>,
        /// Refresh token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
    },
    /// A password reset signed the account in, but the session must finish the account
    /// access review first.
    AccessReviewRequired {
        /// Access token lifetime in seconds.
        expires_in: u64,
        /// Access token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        access_token: Option<String>,
        /// Refresh token for a Bearer client (never set for browser cookie sessions).
        #[serde(skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
    },
    /// First factor verified; a second-factor challenge must be completed.
    MfaRequired {
        /// Opaque token identifying the pending MFA flow.
        flow_token: String,
        /// Lifetime of the MFA flow in seconds.
        expires_in: u64,
        /// Second-factor methods available for this account.
        methods: Vec<aster_drive_model::types::MfaMethod>,
    },
}

/// Request body for confirming a recent sign-in (`/auth/reverify`), with the account's
/// password or a TOTP code.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ReverifyReq {
    /// Account password; required when confirming with a TOTP `code`.
    #[serde(default)]
    pub password: Option<String>,
    /// TOTP code; required when confirming with the account's password.
    #[serde(default)]
    pub code: Option<String>,
}

/// Generic message-only response (used after email operations).
#[derive(serde::Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ActionMessageResp {
    /// Human-readable confirmation message.
    pub message: String,
}

/// Update the user's avatar source.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct UpdateAvatarSourceReq {
    /// New avatar source (`none`, `gravatar`, or `upload`).
    pub source: aster_drive_model::types::AvatarSource,
}

/// Update display name in user profile.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct UpdateProfileReq {
    /// New display name; `None` leaves the current name untouched.
    pub display_name: Option<String>,
}

/// Change the authenticated user's password.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct ChangePasswordReq {
    /// Current password, for re-authentication. Omit it (or send `null`) to set the
    /// first password of an account that has none: the recent sign-in proves the request.
    /// An account that has a password answers `auth.current_password_required` without it.
    #[serde(default)]
    pub current_password: Option<String>,
    /// New password to set.
    pub new_password: String,
    /// TOTP second-factor code, required when the account has TOTP enabled.
    #[serde(default)]
    pub code: Option<String>,
}

/// Query parameters for `/auth/me`.
#[derive(Deserialize)]
#[cfg_attr(
    all(debug_assertions, feature = "openapi"),
    derive(IntoParams, ToSchema)
)]
pub struct MeQuery {
    /// Comma-separated field groups to include: profile, preferences, quota, session.
    pub fields: Option<String>,
}

impl MeQuery {
    /// Parses the comma-separated `fields` value into response field groups.
    ///
    /// Returns `Ok(None)` when the value is absent or trims to nothing;
    /// unknown field names return a validation error.
    pub fn selected_fields(&self) -> Result<Option<MeResponseFields>> {
        let Some(fields) = self.fields.as_deref() else {
            return Ok(None);
        };

        let fields = fields.trim();
        if fields.is_empty() {
            return Ok(None);
        }

        let mut selected = Vec::new();
        for raw_field in fields.split(',') {
            let field = raw_field.trim().to_ascii_lowercase();
            if field.is_empty() {
                continue;
            }
            selected.push(match field.as_str() {
                "profile" => MeResponseField::Profile,
                "preferences" => MeResponseField::Preferences,
                "quota" => MeResponseField::Quota,
                "session" => MeResponseField::Session,
                _ => {
                    return Err(AsterError::validation_error(format!(
                        "invalid auth/me field '{raw_field}'"
                    )));
                }
            });
        }

        if selected.is_empty() {
            Ok(None)
        } else {
            Ok(Some(MeResponseFields::from_fields(selected)))
        }
    }
}

/// Request a password reset email.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasswordResetRequestReq {
    /// Email address of the account to send the reset link to.
    pub email: String,
}

/// Confirm a password reset with the token from the email.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasswordResetConfirmReq {
    /// One-time token from the reset email.
    pub token: String,
    /// New password to set.
    pub new_password: String,
}

/// Request an email address change.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct RequestEmailChangeReq {
    /// Email address to change to; a verification link is sent to it.
    pub new_email: String,
}

/// Start registering a passkey for the authenticated user.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasskeyRegisterStartReq {
    /// Display name for the new passkey; `None` falls back to a server
    /// default derived from the account.
    pub name: Option<String>,
}

/// Finish registering a passkey for the authenticated user.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasskeyRegisterFinishReq {
    /// Flow ID returned by the registration start call.
    pub flow_id: String,
    /// Raw browser WebAuthn attestation response.
    pub credential: serde_json::Value,
    /// Display name override for the passkey; `None` keeps the name chosen
    /// at registration start.
    pub name: Option<String>,
}

/// Rename an existing passkey.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PatchPasskeyReq {
    /// New display name for the passkey.
    pub name: String,
}

/// Start a passkey login challenge.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasskeyLoginStartReq {
    /// Keep WebAuthn conditional mediation (autofill UI) for the challenge;
    /// defaults to `false`.
    pub conditional: Option<bool>,
}

/// Finish a passkey login challenge.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PasskeyLoginFinishReq {
    /// Flow ID returned by the login start call.
    pub flow_id: String,
    /// Raw browser WebAuthn assertion response.
    pub credential: serde_json::Value,
}
