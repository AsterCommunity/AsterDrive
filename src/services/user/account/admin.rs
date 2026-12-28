use aster_forge_db::transaction::with_transaction_effects;
use chrono::{DateTime, Utc};
use rand::RngExt;
use sea_orm::Set;
use serde::Serialize;

use crate::db::repository::{account_profile_repo, user_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    auth::{admin_rules, local},
    commit_effects::{CommitEffects, StorageCommitEffects},
    ops::audit::{self, AuditContext, AuditRequestInfo},
    user::profile,
    workspace::scope::WorkspaceResourceScope,
};
use aster_drive_model::types::{UserRole, UserStatus};
use aster_forge_auth::AccountId;
use aster_forge_auth::AuthConnection;
use aster_forge_auth::accounts::lifecycle::{AdminChange, NameAfterDeletion, PasswordChangeDue};
use aster_forge_auth::flows::{AccountDeletion, AdminOutcome};
use aster_forge_auth::sessions::{Actor, AdminLock, Recency};

use super::queries::{get, to_user_info};

const GENERATED_PASSWORD_LENGTH: usize = 24;
const GENERATED_PASSWORD_UPPERCASE: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const GENERATED_PASSWORD_LOWERCASE: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const GENERATED_PASSWORD_DIGITS: &[u8] = b"23456789";
const GENERATED_PASSWORD_SYMBOLS: &[u8] = b"!@#$%^&*-_+=";
const GENERATED_PASSWORD_CHARSET: &[u8] =
    b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_+=";

/// Result of a successful administrator deletion: the account as it was at
/// the commit. The account's content is purged afterwards by Forge's account
/// purge task, so its counts are not known when the request returns.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct DeletedUserOutput {
    /// ID of the deleted account.
    pub id: i64,
    /// Username as it was before deletion.
    pub username: String,
    /// When the deletion committed.
    #[cfg_attr(
        all(debug_assertions, feature = "openapi"),
        schema(value_type = String)
    )]
    pub deleted_at: DateTime<Utc>,
}

/// Field-level admin update for one user; `None` leaves a field unchanged.
#[derive(Debug, Clone, Copy)]
pub struct UpdateUserInput {
    /// ID of the user to update.
    pub id: i64,
    /// New email verification state; sets or clears `email_verified_at`.
    pub email_verified: Option<bool>,
    /// New account role. Demoting the last active administrator is rejected.
    pub role: Option<UserRole>,
    /// New account status. Disabling the last active administrator is rejected.
    pub status: Option<UserStatus>,
    /// Force the user to change their password before continuing.
    pub must_change_password: Option<bool>,
    /// New storage quota in bytes.
    pub storage_quota: Option<i64>,
    /// Storage policy group to assign; must be enabled and have an assignable target.
    pub policy_group_id: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct UserAuditSnapshot {
    email_verified: bool,
    role: UserRole,
    status: UserStatus,
    must_change_password: bool,
    storage_quota: i64,
    policy_group_id: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct UpdateAuditDiff {
    before: UserAuditSnapshot,
    after: UserAuditSnapshot,
}

/// Payload for creating a user account through the admin API.
#[derive(Debug, Clone, Copy)]
pub struct CreateUserInput<'a> {
    /// Unique login name for the new account.
    pub username: &'a str,
    /// Email address bound to the new account.
    pub email: &'a str,
    /// Initial login credential; blank or `None` generates a temporary one.
    pub password: Option<&'a str>,
    /// Require a credential change at first login; forced anyway when one is generated.
    pub must_change_password: Option<bool>,
}

/// Result of a successful admin user creation.
#[derive(Debug, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(utoipa::ToSchema))]
pub struct CreateUserOutput {
    /// Fully populated info of the created account.
    pub user: super::models::UserInfo,
    /// Temporary credential echoed back once, only when the server generated it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated_password: Option<String>,
}

fn generate_temporary_password() -> String {
    let mut rng = rand::rng();
    let mut bytes = Vec::with_capacity(GENERATED_PASSWORD_LENGTH);
    for charset in [
        GENERATED_PASSWORD_UPPERCASE,
        GENERATED_PASSWORD_LOWERCASE,
        GENERATED_PASSWORD_DIGITS,
        GENERATED_PASSWORD_SYMBOLS,
    ] {
        let index = rng.random_range(0..charset.len());
        #[expect(
            clippy::indexing_slicing,
            reason = "index comes from random_range over charset.len()"
        )]
        bytes.push(charset[index]);
    }
    while bytes.len() < GENERATED_PASSWORD_LENGTH {
        let index = rng.random_range(0..GENERATED_PASSWORD_CHARSET.len());
        #[expect(
            clippy::indexing_slicing,
            reason = "index comes from random_range over GENERATED_PASSWORD_CHARSET.len()"
        )]
        bytes.push(GENERATED_PASSWORD_CHARSET[index]);
    }
    for index in (1..bytes.len()).rev() {
        let swap_index = rng.random_range(0..=index);
        bytes.swap(index, swap_index);
    }
    bytes.into_iter().map(|byte| byte as char).collect()
}

/// Creates a user account via the local credential flow.
///
/// A blank or omitted credential is replaced by a server-generated temporary
/// one, which is validated and always marked as requiring change at first
/// login.
pub async fn create(
    state: &impl SharedRuntimeState,
    input: CreateUserInput<'_>,
) -> Result<CreateUserOutput> {
    crate::services::system_setup::require_ready(state.writer_db()).await?;
    let explicit_password = input.password.filter(|value| !value.trim().is_empty());
    let generated_password = explicit_password
        .is_none()
        .then(generate_temporary_password);
    let password = generated_password
        .as_deref()
        .or(explicit_password)
        .ok_or_else(|| {
            AsterError::internal_error("temporary password generation returned no password")
        })?;
    local::validate_password(password)?;
    let must_change_password =
        generated_password.is_some() || input.must_change_password.unwrap_or(false);
    let user = local::create_user_by_admin(
        state,
        input.username,
        input.email,
        password,
        must_change_password,
    )
    .await?;
    Ok(CreateUserOutput {
        user: get(state, user.id).await?,
        generated_password,
    })
}

/// Same as [`create`], plus an `AdminCreateUser` audit entry recording the new
/// account state and whether a temporary credential was generated.
pub async fn create_with_audit(
    state: &impl SharedRuntimeState,
    input: CreateUserInput<'_>,
    audit_ctx: &AuditContext,
) -> Result<CreateUserOutput> {
    let output = create(state, input).await?;
    let user = &output.user;
    let temporary_password_generated = output.generated_password.is_some();
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminCreateUser,
        crate::services::ops::audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        || {
            audit::details(audit::AdminCreateUserDetails {
                email: &user.email,
                email_verified: user.email_verified,
                role: user.role,
                status: user.status,
                must_change_password: user.must_change_password,
                temporary_password_generated,
                storage_quota: user.storage_quota,
                policy_group_id: user.policy_group_id,
            })
        },
    )
    .await;
    Ok(output)
}

/// Applies the non-`None` fields of `input` to the target user.
///
/// The initial admin account (id 1) cannot be disabled, demoted, or
/// unverified. Changing status, email verification, or the must-change
/// credential flag bumps the session version and revokes all active sessions.
pub async fn update(
    state: &impl SharedRuntimeState,
    input: UpdateUserInput,
) -> Result<super::models::UserInfo> {
    let (user, _) = update_with_audit_diff(state, input).await?;
    Ok(user)
}

async fn update_with_audit_diff(
    state: &impl SharedRuntimeState,
    input: UpdateUserInput,
) -> Result<(super::models::UserInfo, UpdateAuditDiff)> {
    let UpdateUserInput {
        id,
        email_verified,
        role,
        status,
        must_change_password,
        storage_quota,
        policy_group_id,
    } = input;
    if let Some(group_id) = policy_group_id {
        let group =
            crate::db::repository::policy_group_repo::find_group_by_id(state.writer_db(), group_id)
                .await?;
        if !group.is_enabled {
            return Err(AsterError::validation_error(
                "cannot assign a disabled storage policy group",
            ));
        }
        if !crate::db::repository::policy_placement_repo::group_has_assignable_target(
            state.writer_db(),
            group_id,
        )
        .await?
        {
            return Err(AsterError::validation_error(
                "cannot assign a storage policy group without an assignable target",
            ));
        }
    }
    let context = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    let kernel = state.account_kernel();
    let (refused, before) = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        CommitEffects::new(state),
        async |auth, effects| -> Result<(bool, UserAuditSnapshot)> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(auth, &Actor::Offline, AccountId::new(id), Recency::Any)
                .await
                .map_err(AsterError::from)?
            else {
                return Err(AsterError::record_not_found(format!("user #{id}")));
            };
            let txn = held.auth().transaction();
            let profile_before = account_profile_repo::lock_by_id(&txn, id).await?;
            let current = user_repo::user_from_account(held.target(), profile_before.as_ref());
            let before = UserAuditSnapshot {
                email_verified: local::is_email_verified(&current),
                role: current.role,
                status: current.status,
                must_change_password: current.must_change_password,
                storage_quota: current.storage_quota,
                policy_group_id: current.policy_group_id,
            };
            let mut changes: Vec<AdminChange<'static>> = Vec::new();
            if let Some(is_verified) = email_verified {
                match (is_verified, before.email_verified) {
                    (true, false) => changes.push(AdminChange::Prove),
                    (false, true) => changes.push(AdminChange::Unprove),
                    _ => {}
                }
            }
            if let Some(new_status) = status
                && new_status != before.status
            {
                changes.push(AdminChange::Status(match new_status {
                    UserStatus::Active => aster_forge_auth::accounts::AccountStatus::Active,
                    UserStatus::Disabled => aster_forge_auth::accounts::AccountStatus::Disabled,
                }));
            }
            if let Some(required) = must_change_password {
                if required && !before.must_change_password {
                    changes.push(AdminChange::PasswordChange(PasswordChangeDue::Required));
                } else if !required && before.must_change_password {
                    changes.push(AdminChange::PasswordChange(PasswordChangeDue::Waived));
                }
            }
            let maybe_administered = if !changes.is_empty() {
                let administered = kernel
                    .flows()
                    .administer_in(held, &changes, &context, effects.mail_wake())
                    .await
                    .map_err(crate::services::auth::kernel::map_flow_error)?;
                match administered.outcome() {
                    AdminOutcome::Done | AdminOutcome::NothingToDo => Some(administered),
                    AdminOutcome::Refused => return Ok((true, before)),
                    other @ AdminOutcome::UsernameTaken
                    | other @ AdminOutcome::EmailTaken
                    | other @ AdminOutcome::AwaitsActivation => {
                        return Err(AsterError::validation_error(format!(
                            "administrator change refused: {}",
                            other.as_str()
                        )));
                    }
                }
            } else {
                None
            };
            if let Some(new_role) = role {
                admin_rules::ensure_role_change_keeps_active_administrator(
                    &txn,
                    kernel.accounts(),
                    state.system_config(),
                    id,
                    new_role,
                )
                .await?;
            }
            let now = state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                .map_err(|error| AsterError::internal_error(error.to_string()))?;
            match profile_before {
                Some(current) => {
                    let mut active: aster_drive_model::entities::account_profile::ActiveModel =
                        current.into();
                    if let Some(new_role) = role {
                        active.role = Set(new_role);
                    }
                    if let Some(quota) = storage_quota {
                        active.storage_quota = Set(quota);
                    }
                    if let Some(group_id) = policy_group_id {
                        active.policy_group_id = Set(Some(group_id));
                    }
                    active.updated_at = Set(now);
                    account_profile_repo::update(&txn, active).await?;
                }
                None => {
                    let mut active =
                        crate::services::user::profile::shared::default_profile_active_model(
                            id, now,
                        );
                    if let Some(new_role) = role {
                        active.role = Set(new_role);
                    }
                    if let Some(quota) = storage_quota {
                        active.storage_quota = Set(quota);
                    }
                    if let Some(group_id) = policy_group_id {
                        active.policy_group_id = Set(Some(group_id));
                    }
                    account_profile_repo::create(&txn, active).await?;
                }
            }
            drop(maybe_administered);
            Ok((false, before))
        },
    )
    .await?;
    if refused {
        return Err(AsterError::validation_error("administrator change refused"));
    }
    let updated = user_repo::find_by_id(state.writer_db(), state.account_store(), id).await?;
    let user = to_user_info(state, &updated, profile::AvatarAudience::AdminUser).await?;
    let after = UserAuditSnapshot {
        email_verified: user.email_verified,
        role: user.role,
        status: user.status,
        must_change_password: user.must_change_password,
        storage_quota: user.storage_quota,
        policy_group_id: user.policy_group_id,
    };
    if let Some(group_id) = policy_group_id
        && before.policy_group_id != after.policy_group_id
    {
        state.policy_snapshot().set_user_policy_group(id, group_id);
        crate::services::ops::config::runtime::publish_user_policy_group_reload_after_commit(
            state, "update", id,
        )
        .await;
    }
    if before.status != after.status {
        crate::webdav::auth::invalidate_webdav_auth_for_user(state, id).await?;
    }
    Ok((user, UpdateAuditDiff { before, after }))
}

/// Same as [`update`], plus an `AdminUpdateUser` audit entry carrying the
/// before/after snapshot and the list of changed field names.
pub async fn update_with_audit(
    state: &impl SharedRuntimeState,
    input: UpdateUserInput,
    audit_ctx: &AuditContext,
) -> Result<super::models::UserInfo> {
    let (user, diff) = update_with_audit_diff(state, input).await?;
    let changed_fields = changed_drive_user_fields(diff.before, diff.after);
    // Forge's administration flow audits each account-field change (status,
    // email standing, password change, sessions); Drive records the product
    // fields it writes itself in this transaction.
    if changed_fields.is_empty() {
        return Ok(user);
    }
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminUpdateUser,
        crate::services::ops::audit::AuditEntityType::User,
        Some(user.id),
        Some(&user.username),
        || {
            audit::details(audit::AdminUpdateUserDetails {
                changed_fields,
                email_verified: diff.after.email_verified,
                role: diff.after.role,
                status: diff.after.status,
                must_change_password: diff.after.must_change_password,
                storage_quota: diff.after.storage_quota,
                policy_group_id: diff.after.policy_group_id,
                previous_email_verified: diff.before.email_verified,
                previous_role: diff.before.role,
                previous_status: diff.before.status,
                previous_must_change_password: diff.before.must_change_password,
                previous_storage_quota: diff.before.storage_quota,
                previous_policy_group_id: diff.before.policy_group_id,
            })
        },
    )
    .await;
    Ok(user)
}

fn changed_drive_user_fields(
    before: UserAuditSnapshot,
    after: UserAuditSnapshot,
) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if before.role != after.role {
        fields.push("role");
    }
    if before.storage_quota != after.storage_quota {
        fields.push("storage_quota");
    }
    if before.policy_group_id != after.policy_group_id {
        fields.push("policy_group_id");
    }
    fields
}

/// Force-deletes a user account as an administrator.
///
/// The deletion transaction closes the account's access (credentials and
/// public shares, sessions, second factors and reset links) and queues
/// Forge's account purge task in the same transaction; the purge then removes
/// the content in batches and records the account's `purged_at`. A refusal or
/// a failed transaction leaves the account and its content intact; waking the
/// queue after an unknown commit outcome is harmless.
pub async fn force_delete(
    state: &PrimaryAppState,
    target_user_id: i64,
) -> Result<DeletedUserOutput> {
    let context = AuditRequestInfo {
        ip_address: None,
        user_agent: None,
    };
    force_delete_with_context(state, target_user_id, &context).await
}

/// Same as [`force_delete`], carrying the request's audit metadata into the
/// deletion flow's audit entry.
pub async fn force_delete_with_audit(
    state: &PrimaryAppState,
    target_user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<DeletedUserOutput> {
    let context = local::audit_info_from_context(audit_ctx);
    force_delete_with_context(state, target_user_id, &context).await
}

enum DeletionOutcome {
    Deleted(DeletedUserOutput),
    Refused,
    NotFound,
}

async fn force_delete_with_context(
    state: &PrimaryAppState,
    target_user_id: i64,
    context: &AuditRequestInfo,
) -> Result<DeletedUserOutput> {
    let kernel = state.account_kernel();
    let scope = WorkspaceResourceScope::Personal {
        user_id: target_user_id,
    };
    let result = with_transaction_effects(
        &AuthConnection::new(state.writer_db()),
        StorageCommitEffects::new(state),
        async |auth, effects| -> Result<DeletionOutcome> {
            let AdminLock::Held(held) = kernel
                .accounts()
                .lock_for_admin(
                    auth,
                    &Actor::Offline,
                    AccountId::new(target_user_id),
                    Recency::Any,
                )
                .await
                .map_err(AsterError::from)?
            else {
                return Ok(DeletionOutcome::NotFound);
            };
            let username = held.target().username().to_owned();
            match kernel
                .flows()
                .delete_account_in(held, NameAfterDeletion::Release, context)
                .await
                .map_err(crate::services::auth::kernel::map_flow_error)?
            {
                AccountDeletion::Deleted(deleted) => {
                    effects.shared().invalidate_share_targets(scope);
                    effects.shared().invalidate_all_share_tokens();
                    effects.shared().publish_user_policy_group(
                        target_user_id,
                        None,
                        "force_delete",
                    );
                    Ok(DeletionOutcome::Deleted(DeletedUserOutput {
                        id: deleted.id().get(),
                        username,
                        deleted_at: deleted.deleted_at(),
                    }))
                }
                AccountDeletion::Refused => Ok(DeletionOutcome::Refused),
            }
        },
    )
    .await;
    state.task_queue().wake();
    match result? {
        DeletionOutcome::Deleted(output) => Ok(output),
        DeletionOutcome::Refused => Err(AsterError::validation_error(
            "cannot delete the last active administrator",
        )),
        DeletionOutcome::NotFound => Err(AsterError::record_not_found(format!(
            "user #{target_user_id}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{GENERATED_PASSWORD_LENGTH, generate_temporary_password};

    #[test]
    fn generated_temporary_password_always_satisfies_character_class_policy() {
        for _ in 0..256 {
            let password = generate_temporary_password();
            assert_eq!(password.len(), GENERATED_PASSWORD_LENGTH);
            assert!(password.chars().any(|c| c.is_ascii_uppercase()));
            assert!(password.chars().any(|c| c.is_ascii_lowercase()));
            assert!(password.chars().any(|c| c.is_ascii_digit()));
            assert!(
                password
                    .chars()
                    .any(|c| c.is_ascii_graphic() && !c.is_ascii_alphanumeric())
            );
        }
    }
}
