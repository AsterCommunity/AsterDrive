//! 用户邀请注册服务。

use aster_forge_db::transaction;
use chrono::{DateTime, Duration, Utc};
use sea_orm::{ActiveValue::Set, ConnectionTrait};
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::api::api_error_code::ApiErrorCode;
use crate::config::{auth_runtime, branding, local_email_policy::LocalEmailPolicy, site_url};
use crate::db::repository::{user_invitation_repo, user_repo};
use crate::errors::{AsterError, Result, validation_error_with_code};
use crate::runtime::{MailRuntimeState, SharedRuntimeState};
use crate::services::auth::flow::{AuthFlowState, invitation_snapshot};
use crate::services::commit_effects::CommitEffects;
use crate::services::{
    auth::local::{
        ensure_password_login_enabled,
        shared::{
            CreateUserWithRoleInput, create_user_with_role, hash_new_password,
            mail_idempotency_key,
        },
    },
    mail::outbox,
    mail::template::MailTemplatePayload,
};
use aster_drive_model::entities::{user, user_invitation};
use aster_drive_model::types::{UserInvitationStatus, UserRole, UserStatus};
use aster_forge_api::{CursorPage, PageLimit, StringIdCursor};
use aster_forge_crypto as hash;
use aster_forge_mail::MailSupersede;
use aster_forge_utils::{id, numbers::u64_to_i64};

/// Admin-facing view of one user invitation.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct AdminUserInvitationInfo {
    /// Database ID of the invitation.
    pub id: i64,
    /// Email address the invitation was sent to.
    pub email: String,
    /// Lifecycle state: pending, accepted, expired, or revoked.
    pub status: UserInvitationStatus,
    /// ID of the admin who created the invitation.
    pub invited_by: i64,
    /// ID of the account created by accepting the invitation.
    pub accepted_user_id: Option<i64>,
    /// Time after which a pending invitation expires (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
    /// When the invitation was created (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub created_at: DateTime<Utc>,
    /// When the invitation row was last updated (UTC).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: DateTime<Utc>,
    /// When the invitation was accepted (UTC), if accepted.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub accepted_at: Option<DateTime<Utc>>,
    /// When the invitation was revoked (UTC), if revoked.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = Option<String>))]
    pub revoked_at: Option<DateTime<Utc>>,
    /// Accept URL containing the one-time token; only included right after creation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invitation_url: Option<String>,
    /// Whether the invitation mail was enqueued during creation.
    pub mail_queued: bool,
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

/// Creates a pending invitation for `email` and enqueues the invitation mail.
///
/// Any earlier pending invitation for the same email is revoked first, so
/// only the newest token stays usable. The token itself is never stored,
/// only its SHA-256 hash.
pub async fn create_invitation(
    state: &impl MailRuntimeState,
    email: &str,
    invited_by: i64,
) -> Result<AdminUserInvitationInfo> {
    let email = aster_forge_validation::email::NormalizedEmail::parse(email)?.into_string();
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(&email)?;

    let token = id::new_short_token();
    let token_hash = hash::sha256_hex(token.as_bytes());
    let now = Utc::now();
    let invitation_ttl_secs = u64_to_i64(
        auth_runtime::user_invitation_ttl_secs(state.runtime_config()),
        "user invitation ttl",
    )?;
    if invitation_ttl_secs <= 0 {
        return Err(invitation_invalid_error());
    }
    let expires_at = now + Duration::seconds(invitation_ttl_secs);
    let invitation_url = invitation_url(state.runtime_config(), &token);
    let expires_in = format_mail_duration_seconds(invitation_ttl_secs);
    let site_name = branding::title_or_default(state.runtime_config());

    let txn = transaction::begin_write(state.writer_db()).await?;
    let result = async {
        ensure_email_available(&txn, &email).await?;
        for existing in user_invitation_repo::find_pending_by_email(&txn, &email).await? {
            user_invitation_repo::mark_revoked_if_pending(&txn, existing.id).await?;
        }

        let invitation = user_invitation_repo::create(
            &txn,
            user_invitation::ActiveModel {
                email: Set(email.clone()),
                token_hash: Set(token_hash),
                status: Set(UserInvitationStatus::Pending),
                invited_by: Set(invited_by),
                accepted_user_id: Set(None),
                expires_at: Set(expires_at),
                created_at: Set(now),
                updated_at: Set(now),
                accepted_at: Set(None),
                revoked_at: Set(None),
                ..Default::default()
            },
        )
        .await?;

        let key = mail_idempotency_key("user-invitation", &invitation.id.to_string())?;
        let payload = MailTemplatePayload::user_invitation(
            &email,
            &invitation_url,
            &site_name,
            &expires_in,
        );
        let request = payload.outbox_create(key, &email, None, MailSupersede::Unsent)?;
        outbox::enqueue(state, &txn, request).await?;

        Ok::<_, AsterError>(invitation)
    }
    .await;
    let invitation = match result {
        Ok(invitation) => {
            transaction::commit(txn).await?;
            state.mail_outbox_wakeup().notify();
            invitation
        }
        Err(error) => {
            transaction::rollback(txn).await?;
            return Err(error);
        }
    };

    Ok(to_admin_info(invitation, Some(invitation_url), true))
}

/// Lists invitations for the admin console with cursor pagination, newest
/// first; expired pending invitations are reported as expired without touching
/// the rows.
pub async fn list_invitations(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
) -> Result<CursorPage<AdminUserInvitationInfo, StringIdCursor>> {
    let page = user_invitation_repo::find_cursor(state.writer_db(), limit, cursor).await?;
    let items = page
        .items
        .into_iter()
        .map(|item| to_admin_info(invitation_list_view(item), None, false))
        .collect();
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Marks a pending invitation as revoked; its token becomes unusable.
///
/// Fails when the invitation is not in pending state.
pub async fn revoke_invitation(
    state: &impl SharedRuntimeState,
    id: i64,
) -> Result<AdminUserInvitationInfo> {
    let invitation = user_invitation_repo::find_by_id(state.writer_db(), id).await?;
    let invitation = refresh_expired_status(state.writer_db(), invitation).await?;
    if invitation.status != UserInvitationStatus::Pending {
        return Err(invitation_status_error(invitation.status));
    }

    if !user_invitation_repo::mark_revoked_if_pending(state.writer_db(), invitation.id).await? {
        return Err(current_invitation_status_error(state.writer_db(), invitation.id).await);
    }

    let invitation = user_invitation_repo::find_by_id(state.writer_db(), id).await?;
    Ok(to_admin_info(invitation, None, false))
}

/// Validates an invitation token for the public sign-up page and returns the
/// email it will register plus its expiry.
pub async fn verify_public_invitation(
    state: &impl SharedRuntimeState,
    token: &str,
) -> Result<PublicUserInvitationInfo> {
    let invitation = find_valid_invitation_by_token(state.writer_db(), token).await?;
    Ok(PublicUserInvitationInfo {
        email: invitation.email,
        expires_at: invitation.expires_at,
    })
}

/// Consumes a valid invitation token and creates the account it was issued
/// for.
///
/// The account is created as an active, verified `User` with the given
/// username and credential; email verification is inherited from the
/// invitation. The token must still be pending and unexpired, and the email
/// must not have been taken in the meantime.
pub async fn accept_invitation(
    state: &impl SharedRuntimeState,
    token: &str,
    username: &str,
    password: &str,
) -> Result<user::Model> {
    ensure_password_login_enabled(state)?;
    let token_hash = invitation_token_hash(token)?;
    let invitation = find_valid_invitation_by_token(state.writer_db(), token).await?;
    LocalEmailPolicy::from_runtime_config(state.runtime_config()).check(&invitation.email)?;
    ensure_email_available(state.writer_db(), &invitation.email).await?;
    let password_hash = hash_new_password(state, password).await?;

    let user = transaction::with_transaction_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let Some(invitation) =
                user_invitation_repo::find_by_token_hash(txn, &token_hash).await?
            else {
                return Err(invitation_invalid_error());
            };
            let invitation = refresh_expired_status(txn, invitation).await?;
            ensure_invitation_flow_active(&invitation)?;
            ensure_invitation_not_expired(txn, &invitation).await?;
            LocalEmailPolicy::from_runtime_config(state.runtime_config())
                .check(&invitation.email)?;
            ensure_email_available(txn, &invitation.email).await?;

            let user = create_user_with_role(
                txn,
                state,
                CreateUserWithRoleInput {
                    username,
                    email: &invitation.email,
                    password_hash: &password_hash,
                    role: UserRole::User,
                    status: UserStatus::Active,
                    must_change_password: false,
                    email_verified_at: Some(Utc::now()),
                },
            )
            .await?;
            if !user_invitation_repo::mark_accepted_if_pending(txn, invitation.id, user.id).await? {
                return Err(current_invitation_status_error(txn, invitation.id).await);
            }
            if user.policy_group_id.is_some() {
                effects.publish_user_policy_group(
                    user.id,
                    user.policy_group_id,
                    "accept_invitation",
                );
            }
            Ok::<_, AsterError>(user)
        },
    )
    .await?;
    Ok(user)
}

async fn find_valid_invitation_by_token<C: ConnectionTrait>(
    db: &C,
    token: &str,
) -> Result<user_invitation::Model> {
    let token_hash = invitation_token_hash(token)?;
    let Some(invitation) = user_invitation_repo::find_by_token_hash(db, &token_hash).await? else {
        return Err(invitation_invalid_error());
    };
    let invitation = refresh_expired_status(db, invitation).await?;
    ensure_invitation_flow_active(&invitation)?;
    ensure_invitation_not_expired(db, &invitation).await?;
    Ok(invitation)
}

async fn refresh_expired_status<C: ConnectionTrait>(
    db: &C,
    mut invitation: user_invitation::Model,
) -> Result<user_invitation::Model> {
    if invitation.status == UserInvitationStatus::Pending && invitation.expires_at <= Utc::now() {
        if !user_invitation_repo::mark_expired_if_pending(db, invitation.id).await? {
            return user_invitation_repo::find_by_id(db, invitation.id).await;
        }
        invitation.status = UserInvitationStatus::Expired;
        invitation.updated_at = Utc::now();
    }
    Ok(invitation)
}

fn invitation_list_view(mut invitation: user_invitation::Model) -> user_invitation::Model {
    if invitation.status == UserInvitationStatus::Pending && invitation.expires_at <= Utc::now() {
        invitation.status = UserInvitationStatus::Expired;
    }
    invitation
}

async fn ensure_invitation_not_expired<C: ConnectionTrait>(
    db: &C,
    invitation: &user_invitation::Model,
) -> Result<()> {
    if invitation.expires_at > Utc::now() {
        return Ok(());
    }
    if !user_invitation_repo::mark_expired_if_pending(db, invitation.id).await? {
        return Err(current_invitation_status_error(db, invitation.id).await);
    }
    Err(invitation_status_error(UserInvitationStatus::Expired))
}

fn ensure_invitation_flow_active(invitation: &user_invitation::Model) -> Result<()> {
    match invitation_snapshot(invitation, Utc::now()).state {
        AuthFlowState::RecoveryPending => Ok(()),
        AuthFlowState::Expired => Err(invitation_status_error(UserInvitationStatus::Expired)),
        AuthFlowState::Cancelled => Err(invitation_status_error(UserInvitationStatus::Revoked)),
        AuthFlowState::Completed => Err(invitation_status_error(UserInvitationStatus::Accepted)),
        AuthFlowState::FirstFactorPending
        | AuthFlowState::SecondFactorPending
        | AuthFlowState::Processing
        | AuthFlowState::PasswordChangeRequired
        | AuthFlowState::Authenticated
        | AuthFlowState::Failed
        | AuthFlowState::Consumed => Err(invitation_invalid_error()),
    }
}

async fn ensure_email_available<C: ConnectionTrait>(db: &C, email: &str) -> Result<()> {
    if user_repo::find_by_email(db, email).await?.is_some()
        || user_repo::find_by_pending_email(db, email).await?.is_some()
    {
        return Err(validation_error_with_code(
            ApiErrorCode::AuthEmailExists,
            "email already exists",
        ));
    }
    Ok(())
}

fn invitation_token_hash(token: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(invitation_invalid_error());
    }
    Ok(hash::sha256_hex(token.as_bytes()))
}

fn invitation_url(runtime_config: &crate::config::RuntimeConfig, token: &str) -> String {
    site_url::public_app_url_or_path(runtime_config, &format!("/invite/{token}"))
}

fn format_mail_duration_seconds(total_secs: i64) -> String {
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

fn to_admin_info(
    invitation: user_invitation::Model,
    invitation_url: Option<String>,
    mail_queued: bool,
) -> AdminUserInvitationInfo {
    AdminUserInvitationInfo {
        id: invitation.id,
        email: invitation.email,
        status: invitation.status,
        invited_by: invitation.invited_by,
        accepted_user_id: invitation.accepted_user_id,
        expires_at: invitation.expires_at,
        created_at: invitation.created_at,
        updated_at: invitation.updated_at,
        accepted_at: invitation.accepted_at,
        revoked_at: invitation.revoked_at,
        invitation_url,
        mail_queued,
    }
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

async fn current_invitation_status_error<C: ConnectionTrait>(db: &C, id: i64) -> AsterError {
    match user_invitation_repo::find_by_id(db, id).await {
        Ok(invitation) => invitation_status_error(invitation.status),
        Err(error) => error,
    }
}
