use aster_forge_db::transaction;
use rand::RngExt;
use sea_orm::{ActiveModelTrait, Set};
use serde::Serialize;

use crate::db::repository::{
    auth_session_repo, file_repo, folder_repo, share_repo, upload_session_repo, user_profile_repo,
    user_repo, webdav_account_repo,
};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    auth::local,
    commit_effects::{CommitEffects, StorageCommitEffects},
    events::storage_change,
    files::trash::coordination::PurgeGuard,
    ops::audit::{self, AuditContext},
    user::profile,
    workspace::scope::WorkspaceResourceScope,
};
use aster_drive_model::entities::user;
use aster_drive_model::types::{LockWorkspaceType, UserRole, UserStatus};
use aster_forge_utils::numbers::usize_to_u64;

use super::queries::{get, to_user_info};

const GENERATED_PASSWORD_LENGTH: usize = 24;
const GENERATED_PASSWORD_UPPERCASE: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const GENERATED_PASSWORD_LOWERCASE: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const GENERATED_PASSWORD_DIGITS: &[u8] = b"23456789";
const GENERATED_PASSWORD_SYMBOLS: &[u8] = b"!@#$%^&*-_+=";
const GENERATED_PASSWORD_CHARSET: &[u8] =
    b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_+=";

/// Aggregate counts produced by a successful force-delete of a user.
#[derive(Debug, Clone)]
pub struct ForceDeleteSummary {
    /// ID of the deleted user.
    pub user_id: i64,
    /// Username of the deleted user.
    pub username: String,
    /// Number of files permanently purged along with the account.
    pub file_count: usize,
    /// Number of folders deleted along with the account.
    pub folder_count: usize,
    /// Number of share links removed.
    pub share_count: u64,
    /// Number of WebDAV accounts removed.
    pub webdav_account_count: u64,
    /// Number of upload sessions cleaned up.
    pub upload_session_count: u64,
    /// Number of resource locks held by the user that were released.
    pub lock_count: u64,
}

/// Field-level admin update for one user; `None` leaves a field unchanged.
#[derive(Debug, Clone, Copy)]
pub struct UpdateUserInput {
    /// ID of the user to update.
    pub id: i64,
    /// New email verification state; sets or clears `email_verified_at`.
    pub email_verified: Option<bool>,
    /// New account role. Demoting the initial admin account is rejected.
    pub role: Option<UserRole>,
    /// New account status. Disabling the initial admin account is rejected.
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
        bytes.push(charset[index]);
    }
    while bytes.len() < GENERATED_PASSWORD_LENGTH {
        let index = rng.random_range(0..GENERATED_PASSWORD_CHARSET.len());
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
    if id == 1 {
        if let Some(ref status) = status
            && !status.is_active()
        {
            return Err(AsterError::validation_error(
                "cannot disable the initial admin account",
            ));
        }
        if let Some(ref role) = role
            && !role.is_admin()
        {
            return Err(AsterError::validation_error(
                "cannot demote the initial admin account",
            ));
        }
        if email_verified == Some(false) {
            return Err(AsterError::validation_error(
                "cannot unverify the initial admin account",
            ));
        }
    }

    let existing = user_repo::find_by_id(state.writer_db(), id).await?;
    let existing_policy_group_id = existing.policy_group_id;
    let existing_email_verified = local::is_email_verified(&existing);
    let before = UserAuditSnapshot {
        email_verified: existing_email_verified,
        role: existing.role,
        status: existing.status,
        must_change_password: existing.must_change_password,
        storage_quota: existing.storage_quota,
        policy_group_id: existing.policy_group_id,
    };
    let email_verified_changed =
        email_verified.is_some_and(|value| value != existing_email_verified);
    let status_changed = status.is_some_and(|value| value != existing.status);
    let must_change_password_changed =
        must_change_password.is_some_and(|value| value != existing.must_change_password);
    let policy_group_changed =
        policy_group_id.is_some_and(|group_id| existing_policy_group_id != Some(group_id));
    let mut active: user::ActiveModel = existing.into();
    if let Some(is_verified) = email_verified
        && is_verified != existing_email_verified
    {
        active.email_verified_at = Set(is_verified.then_some(
            state.forge_stores().clock.now_unlocked(
                aster_forge_db::clock::WaitBound::RowLocksOf("a user account transaction"),
            )?,
        ));
    }
    if let Some(role) = role {
        active.role = Set(role);
    }
    if let Some(status) = status {
        active.status = Set(status);
    }
    if let Some(must_change_password) = must_change_password {
        active.must_change_password = Set(must_change_password);
    }
    if let Some(storage_quota) = storage_quota {
        active.storage_quota = Set(storage_quota);
    }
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
        active.policy_group_id = Set(Some(group_id));
    }
    active.updated_at = Set(state.forge_stores().clock.now_unlocked(
        aster_forge_db::clock::WaitBound::RowLocksOf("a user account transaction"),
    )?);
    let updated = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            if status_changed || email_verified_changed || must_change_password_changed {
                user_repo::bump_session_version(txn, id).await?;
            }
            let updated = active
                .update(txn)
                .await
                .map_aster_err(AsterError::database_operation)?;
            if status_changed || email_verified_changed || must_change_password_changed {
                auth_session_repo::delete_all_for_user(txn, updated.id).await?;
            }
            if policy_group_changed {
                effects.publish_user_policy_group(updated.id, updated.policy_group_id, "update");
            }
            if status_changed {
                effects.invalidate_webdav_auth_for_user(id);
            }
            Ok::<_, AsterError>(updated)
        },
    )
    .await?;
    let user = to_user_info(state, &updated, profile::AvatarAudience::AdminUser).await?;
    let after = UserAuditSnapshot {
        email_verified: user.email_verified,
        role: user.role,
        status: user.status,
        must_change_password: user.must_change_password,
        storage_quota: user.storage_quota,
        policy_group_id: user.policy_group_id,
    };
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
    let changed_fields = changed_user_fields(diff.before, diff.after);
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

fn changed_user_fields(before: UserAuditSnapshot, after: UserAuditSnapshot) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if before.email_verified != after.email_verified {
        fields.push("email_verified");
    }
    if before.role != after.role {
        fields.push("role");
    }
    if before.status != after.status {
        fields.push("status");
    }
    if before.must_change_password != after.must_change_password {
        fields.push("must_change_password");
    }
    if before.storage_quota != after.storage_quota {
        fields.push("storage_quota");
    }
    if before.policy_group_id != after.policy_group_id {
        fields.push("policy_group_id");
    }
    fields
}

/// Force-deletes a user and everything the account owns (irreversible).
///
/// Every database change commits in one transaction ([`force_delete_on`]):
/// a failure that rolls the transaction back leaves the account, its files,
/// folders, shares, WebDAV accounts and upload sessions intact. An unknown
/// commit outcome gives no such guarantee: the error is returned, but the
/// account and its data may already be gone. Cache invalidations and the
/// policy group reload run when the commit succeeded or its outcome is
/// unknown; blob, upload-session and avatar objects are deleted only after a
/// confirmed commit.
pub async fn force_delete(
    state: &PrimaryAppState,
    target_user_id: i64,
) -> Result<ForceDeleteSummary> {
    // Cheap early rejection; `force_delete_on` re-checks on the locked row.
    let user = user_repo::find_by_id(state.writer_db(), target_user_id).await?;
    ensure_force_deletable(&user)?;
    tracing::warn!(
        "force-deleting user #{} ({}), cascading all data",
        user.id,
        user.username
    );
    let summary = transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            force_delete_on(
                txn,
                effects,
                target_user_id,
                state.forge_stores.clock.as_ref(),
            )
            .await
        },
    )
    .await?;
    tracing::info!(
        "force-deleted user #{} ({}) and all associated data ({} files, {} folders)",
        summary.user_id,
        summary.username,
        summary.file_count,
        summary.folder_count,
    );
    Ok(summary)
}

/// Deletes the account and its personal workspace inside the caller's
/// transaction and records the follow-up effects.
///
/// Lock order matches the other destructive workspace mutations: the
/// personal workspace mutation lock (trash admission) first, then the user row
/// (storage usage), then file, blob and remaining rows.
pub(crate) async fn force_delete_on<C>(
    txn: &C,
    effects: &mut StorageCommitEffects,
    target_user_id: i64,
    clock: &dyn aster_forge_utils::time::Clock,
) -> Result<ForceDeleteSummary>
where
    C: aster_forge_db::transaction::InTransaction,
{
    let scope = WorkspaceResourceScope::Personal {
        user_id: target_user_id,
    };
    PurgeGuard::Mutation.enforce_on(txn, scope, clock).await?;
    let now = clock.now();
    let user = user_repo::lock_by_id(txn, target_user_id).await?;
    ensure_force_deletable(&user)?;

    let share_count = share_repo::delete_all_by_user(txn, target_user_id).await?;
    if share_count > 0 {
        effects.shared().invalidate_share_targets(scope);
        effects.shared().invalidate_all_share_tokens();
    }

    let all_files = file_repo::find_all_by_user(txn, target_user_id).await?;
    let file_count = all_files.len();
    let parent_ids: Vec<Option<i64>> = all_files.iter().map(|file| file.folder_id).collect();
    let purged =
        crate::services::files::file::purge_files_on(txn, effects, scope, all_files, now).await?;
    if purged.purged > 0 {
        effects.publish_storage_change(
            storage_change::StorageChangeEvent::new_for_resource_scope(
                storage_change::StorageChangeKind::FilePurged,
                scope,
                purged.file_ids.clone(),
                vec![],
                parent_ids,
            )
            .with_storage_delta(-purged.freed_bytes),
        );
    }

    let all_folders = folder_repo::find_all_by_user(txn, target_user_id).await?;
    let folder_count = all_folders.len();
    let folder_ids: Vec<i64> = all_folders.iter().map(|folder| folder.id).collect();
    crate::db::repository::property_repo::delete_all_for_entities(
        txn,
        aster_drive_model::types::EntityType::Folder,
        &folder_ids,
    )
    .await?;
    folder_repo::delete_many(txn, &folder_ids).await?;
    effects.shared().invalidate_all_folder_path_chains();

    let webdav_usernames = webdav_account_repo::find_all_by_user(txn, target_user_id)
        .await?
        .into_iter()
        .map(|account| account.username)
        .collect();
    let webdav_account_count = webdav_account_repo::delete_all_by_user(txn, target_user_id).await?;
    effects
        .shared()
        .invalidate_webdav_auth_for_usernames(webdav_usernames);

    if let Some(profile) = user_profile_repo::find_by_user_id(txn, target_user_id).await? {
        effects.cleanup_avatar_upload(profile);
    }

    // The listed rows stay locked until commit, so none of them can complete
    // or vanish before the delete, and the statuses that decide the remote
    // cleanup below are the committed ones. Upload creation does not lock the
    // user row, so a new session may still commit before the delete; with
    // every listed row pinned, a count mismatch means exactly that. Its temp
    // objects would lose their only handle, so fail and let the
    // administrator retry.
    let upload_sessions = upload_session_repo::lock_all_by_user(txn, target_user_id).await?;
    let upload_session_count = upload_session_repo::delete_all_by_user(txn, target_user_id).await?;
    if usize_to_u64(upload_sessions.len(), "listed upload session count")? != upload_session_count {
        return Err(AsterError::conflict(
            "an upload session was created while the account was being deleted; retry the deletion",
        ));
    }
    effects.cleanup_detached_upload_sessions(upload_sessions);

    let lock_count =
        crate::services::files::lock::delete_all_held_by_on(txn, target_user_id).await?;
    crate::services::files::lock::delete_workspace_namespace_on(
        txn,
        LockWorkspaceType::Personal,
        target_user_id,
    )
    .await?;
    user_repo::delete(txn, target_user_id).await?;
    effects
        .shared()
        .publish_user_policy_group(target_user_id, None, "force_delete");

    Ok(ForceDeleteSummary {
        user_id: user.id,
        username: user.username,
        file_count,
        folder_count,
        share_count,
        webdav_account_count,
        upload_session_count,
        lock_count,
    })
}

fn ensure_force_deletable(user: &user::Model) -> Result<()> {
    if user.id == 1 {
        return Err(AsterError::validation_error(
            "cannot delete the initial admin account",
        ));
    }
    if user.role.is_admin() {
        return Err(AsterError::validation_error(
            "cannot force-delete an admin user, demote to user first",
        ));
    }
    Ok(())
}

/// Same as [`force_delete`], plus an `AdminForceDeleteUser` audit entry with
/// the deletion summary counts.
pub async fn force_delete_with_audit(
    state: &PrimaryAppState,
    target_user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<ForceDeleteSummary> {
    let summary = force_delete(state, target_user_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::AdminForceDeleteUser,
        crate::services::ops::audit::AuditEntityType::User,
        Some(summary.user_id),
        Some(&summary.username),
        || {
            audit::details(audit::AdminForceDeleteUserDetails {
                file_count: summary.file_count,
                folder_count: summary.folder_count,
                share_count: summary.share_count,
                webdav_account_count: summary.webdav_account_count,
                upload_session_count: summary.upload_session_count,
                lock_count: summary.lock_count,
            })
        },
    )
    .await;
    Ok(summary)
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
