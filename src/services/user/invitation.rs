//! Invitations through Forge's account flows (AsterForge #683): an administrator invites an
//! address, Forge mails the link (the only place it goes), and accepting it creates the account
//! with the address proven. Drive keeps who may invite (the admin route's guard and
//! `may_administer_in`), the local address policy, the new account's profile row, and that
//! invitations need mail delivery and a public site URL.
//!
//! Drive's legacy `user_invitations` table is gone: Forge's account adoption migrations clear
//! pending legacy rows and then drop the table; Forge owns invitations from the adoption on.

use aster_forge_api::{CursorPage, DateTimeIdCursor, PageLimit};
use aster_forge_auth::AccountId;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::lifecycle::invitation::State as InvitationState;
use aster_forge_auth::accounts::{Invitation, InvitationId};
use aster_forge_auth::flows::{InvitationAcceptance, InvitationIssue, InvitationRevoke};
use aster_forge_auth::sessions::Actor;
use aster_forge_db::transaction::{with_transaction, with_transaction_effects};
use aster_forge_utils::url::RequestOrigin;
use aster_forge_validation::email::NormalizedEmail;
use chrono::{DateTime, Utc};
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::local_email_policy::LocalEmailPolicy;
use crate::config::mail::runtime_mail_settings;
use crate::constants::USERNAME_POLICY;
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::kernel::map_flow_error;
use crate::services::auth::local;
use crate::services::commit_effects::CommitEffects;
use crate::services::ops::audit::AuditRequestInfo;
use aster_drive_model::types::{UserInvitationStatus, UserRole};

/// Admin-facing view of one user invitation. Its link is never shown: only the invitee's mail
/// carries it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminUserInvitationInfo {
    /// Database ID of the invitation.
    pub id: i64,
    /// Invited address; `None` once accepted (the account has the address then).
    pub email: Option<String>,
    /// Lifecycle state: pending, accepted, expired, or revoked.
    pub status: UserInvitationStatus,
    /// ID of the admin who issued the invitation; `None` for the server's command line.
    pub invited_by: Option<i64>,
    /// ID of the account created by accepting the invitation.
    pub accepted_user_id: Option<i64>,
    /// Time after which a pending invitation expires (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
    /// When the invitation was issued (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// When the invitation row last changed (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
    /// When the invitation was accepted (UTC), if accepted.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub accepted_at: Option<DateTime<Utc>>,
    /// When the invitation was revoked (UTC), if revoked.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub revoked_at: Option<DateTime<Utc>>,
    /// Whether the invitation mail was queued during creation.
    pub mail_queued: bool,
}

impl AdminUserInvitationInfo {
    /// Projects Forge's invitation into the admin view; `mail_queued` is true only on the issue
    /// response, whose transaction enqueued the mail.
    fn from_invitation(invitation: &Invitation, mail_queued: bool) -> Self {
        let status = status_of(invitation.state());
        let ended_at = invitation.ended_at();
        Self {
            id: invitation.id().get(),
            email: invitation.email().map(str::to_owned),
            status,
            invited_by: invitation.issued_by().map(AccountId::get),
            accepted_user_id: invitation.accepted_account().map(AccountId::get),
            expires_at: invitation.expires_at(),
            created_at: invitation.issued_at(),
            updated_at: ended_at.unwrap_or_else(|| invitation.issued_at()),
            accepted_at: if status == UserInvitationStatus::Accepted {
                ended_at
            } else {
                None
            },
            revoked_at: if status == UserInvitationStatus::Revoked {
                ended_at
            } else {
                None
            },
            mail_queued,
        }
    }
}

/// The API status of a stored invitation's Forge state. A stored invitation is never `Absent`.
fn status_of(state: InvitationState) -> UserInvitationStatus {
    match state {
        InvitationState::Pending | InvitationState::Absent => UserInvitationStatus::Pending,
        InvitationState::Expired => UserInvitationStatus::Expired,
        InvitationState::Accepted => UserInvitationStatus::Accepted,
        InvitationState::Revoked => UserInvitationStatus::Revoked,
    }
}

/// Minimal invitation details exposed to the unauthenticated holder of a
/// valid invitation token.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PublicUserInvitationInfo {
    /// Email address the account will be created with; not editable during acceptance.
    pub email: String,
    /// Time after which the invitation can no longer be accepted (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
}

fn invitation_invalid_error() -> AsterError {
    validation_error_with_code(
        ApiErrorCode::AuthInvitationInvalid,
        "invitation token is invalid",
    )
}

fn invitation_status_error(status: UserInvitationStatus) -> AsterError {
    let (code, message) = match status {
        UserInvitationStatus::Pending => (
            ApiErrorCode::AuthInvitationInvalid,
            "invitation is not usable",
        ),
        UserInvitationStatus::Accepted => (
            ApiErrorCode::AuthInvitationAccepted,
            "invitation has already been accepted",
        ),
        UserInvitationStatus::Expired => (
            ApiErrorCode::AuthInvitationExpired,
            "invitation has expired",
        ),
        UserInvitationStatus::Revoked => (
            ApiErrorCode::AuthInvitationRevoked,
            "invitation has been revoked",
        ),
    };
    validation_error_with_code(code, message)
}

fn sign_in_again() -> AsterError {
    crate::errors::auth_sign_in_again("administrator session ended")
}

/// Invites `email`, `actor` acting: any pending invitation to the address is revoked, and the
/// new one's link is mailed to the address and nowhere else. The address must pass the local
/// email policy, and mail delivery must be configured: an invitation is only a mailed link.
///
/// # Errors
///
/// 503 while mail delivery is not configured (`mail.not_configured`);
/// `config.public_site_url_required` without a public site URL; a malformed or refused address;
/// `auth.identifier_exists` for an address a live account has; 429 while the address's
/// invitation mails are used up; `auth.token_invalid` when the administrator's session ended;
/// 403 for a refusal.
pub async fn issue_invitation<S>(
    state: &S,
    actor: Actor<'_>,
    email: &str,
    origin: &RequestOrigin,
    info: &AuditRequestInfo,
) -> Result<AdminUserInvitationInfo>
where
    S: SharedRuntimeState + MailRuntimeState,
{
    if !runtime_mail_settings(state.runtime_config()).is_configured() {
        return Err(AsterError::mail_not_configured(
            "configure mail delivery before inviting: an invitation is only a mail",
        ));
    }
    let email = NormalizedEmail::parse(email)?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(email.as_str())?;
    let flows = state.account_kernel().flows();
    // An address with an account keeps the allowance slot its issue took, and a refusal keeps
    // its audit: both commit before the answer.
    let issued = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        CommitEffects::new(state),
        async |auth, effects| -> Result<InvitationIssue> {
            flows
                .issue_invitation_in(auth, &actor, &email, origin, info, effects.mail_wake())
                .await
                .map_err(map_flow_error)
        },
    )
    .await?;
    match issued {
        InvitationIssue::Issued(invitation) => {
            Ok(AdminUserInvitationInfo::from_invitation(&invitation, true))
        }
        InvitationIssue::EmailTaken => Err(validation_error_with_code(
            ApiErrorCode::AuthEmailExists,
            "email already exists",
        )),
        InvitationIssue::AllowanceUsedUp { retry_after } => {
            let secs = retry_after.as_secs().max(1);
            Err(AsterError::rate_limited(format!(
                "too many invitation emails to this address; retry in {secs} seconds"
            ))
            .with_retry_after(secs))
        }
        InvitationIssue::SignInAgain => Err(sign_in_again()),
        InvitationIssue::Refused => Err(AsterError::auth_forbidden(
            "administrator may not create invitations",
        )),
    }
}

/// Lists invitations for the admin console with cursor pagination, newest first; each is judged
/// as the page is read (a pending one past its expiry is expired). No invitation's link is ever
/// listed.
///
/// # Errors
///
/// The store's error.
pub async fn list_invitations<S>(
    state: &S,
    limit: PageLimit,
    cursor: Option<(DateTime<Utc>, i64)>,
) -> Result<CursorPage<AdminUserInvitationInfo, DateTimeIdCursor>>
where
    S: SharedRuntimeState,
{
    let cursor = cursor.map(|(value, id)| DateTimeIdCursor { value, id });
    let page = state
        .account_kernel()
        .accounts()
        .invitation_page(limit, cursor.as_ref())
        .await?;
    Ok(CursorPage::new(
        page.items
            .iter()
            .map(|invitation| AdminUserInvitationInfo::from_invitation(invitation, false))
            .collect(),
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Revokes the pending invitation `id`, `actor` acting: its link stops working. Only pending
/// invitations can be revoked.
///
/// # Errors
///
/// 404 for an unknown invitation; a validation error naming the status of one that is not
/// pending; `auth.token_invalid` when the administrator's session ended.
pub async fn revoke_invitation<S>(
    state: &S,
    actor: Actor<'_>,
    id: i64,
) -> Result<AdminUserInvitationInfo>
where
    S: SharedRuntimeState,
{
    let flows = state.account_kernel().flows();
    let revoked = with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<InvitationRevoke> {
            flows
                .revoke_invitation_in(auth, &actor, InvitationId::new(id))
                .await
                .map_err(map_flow_error)
        },
    )
    .await?;
    match revoked {
        InvitationRevoke::Revoked(invitation) => {
            Ok(AdminUserInvitationInfo::from_invitation(&invitation, false))
        }
        InvitationRevoke::NotPending(invitation) => {
            Err(invitation_status_error(status_of(invitation.state())))
        }
        InvitationRevoke::NotFound => {
            Err(AsterError::record_not_found("user invitation not found"))
        }
        InvitationRevoke::SignInAgain => Err(sign_in_again()),
    }
}

/// Validates an invitation token for the public sign-up page and returns the email it will
/// register plus its expiry. Every dead link (unknown, expired, revoked or accepted) answers
/// `auth.invitation_invalid`.
///
/// # Errors
///
/// `auth.invitation_invalid`; the local email policy's refusal of the invited address; the
/// store's error.
pub async fn verify_public_invitation<S>(state: &S, token: &str) -> Result<PublicUserInvitationInfo>
where
    S: SharedRuntimeState,
{
    let found = state
        .account_kernel()
        .flows()
        .find_invitation(token.trim())
        .await
        .map_err(map_flow_error)?
        .ok_or_else(invitation_invalid_error)?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(found.email())?;
    Ok(PublicUserInvitationInfo {
        email: found.email().to_owned(),
        expires_at: found.expires_at(),
    })
}

/// Accepts an invitation token: creates the account with the invited address (proven: only the
/// mail to it carried the link), the chosen username and password, writes its profile row, and
/// returns the new account id. Forge audits the acceptance.
///
/// # Errors
///
/// `auth.invitation_invalid` for a link that does not work any more, also when the invitation
/// ended between the page and the acceptance; a malformed username; the password policy's
/// refusal; the local email policy's refusal; `auth.username_exists` or `auth.email_exists`.
pub async fn accept_invitation<S>(
    state: &S,
    token: &str,
    username: &str,
    password: &str,
    info: &AuditRequestInfo,
) -> Result<i64>
where
    S: SharedRuntimeState,
{
    crate::services::system_setup::require_ready(state.writer_db()).await?;
    local::ensure_password_login_enabled(state)?;
    let username = USERNAME_POLICY.parse(username.trim()).map_err(|_| {
        AsterError::validation_error(
            "username must be 4-16 letters, numbers, underscores or hyphens",
        )
    })?;
    // The policy check and Argon2 run before the transaction.
    let password_hash = state
        .account_kernel()
        .credentials()
        .hash_new_password(password)
        .await
        .map_err(|error| local::new_password_error(error, password))?;
    let flows = state.account_kernel().flows();
    let found = flows
        .find_invitation(token.trim())
        .await
        .map_err(map_flow_error)?
        .ok_or_else(invitation_invalid_error)?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(found.email())?;
    with_transaction(
        &AuthConnection::new(state.writer_db()),
        async |auth| -> Result<i64> {
            match flows
                .accept_invitation_in(auth, found, &username, &password_hash, info)
                .await
                .map_err(map_flow_error)?
            {
                InvitationAcceptance::Accepted(created) => {
                    let account = created.account().clone();
                    let id = account.id().get();
                    local::insert_profile(
                        &created.auth().transaction(),
                        state,
                        &account,
                        UserRole::User,
                        None,
                    )
                    .await?;
                    Ok(id)
                }
                InvitationAcceptance::UsernameTaken => Err(validation_error_with_code(
                    ApiErrorCode::AuthUsernameExists,
                    "username already exists",
                )),
                InvitationAcceptance::EmailTaken => Err(validation_error_with_code(
                    ApiErrorCode::AuthEmailExists,
                    "email already exists",
                )),
            }
        },
    )
    .await
}
