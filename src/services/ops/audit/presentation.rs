#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use std::collections::BTreeMap;

use serde_json::Value;

use aster_drive_model::types::{AuditAction, AuditEntityType};

use super::models::{AuditPresentation, AuditPresentationMessage};

fn sensitive_detail_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    [
        "token",
        "secret",
        "password",
        "credential",
        "authorization",
        "signature",
        "accesskey",
        "apikey",
        "session",
        "mfa",
        "otp",
        "totp",
        "bearer",
        "appkey",
        "wopikey",
        "sharetoken",
        "privatekey",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

fn redact_sensitive_details(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|key, value| {
                if sensitive_detail_key(key)
                    && matches!(value, Value::String(_) | Value::Object(_) | Value::Array(_))
                {
                    return false;
                }
                redact_sensitive_details(value);
                true
            });
        }
        Value::Array(values) => values.iter_mut().for_each(redact_sensitive_details),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Deserializes stored audit details and removes sensitive keys recursively.
///
/// Returns `None` when `raw` is absent or not valid JSON; the caller keeps
/// the rest of the entry readable instead of failing the query.
pub fn sanitize_details(raw: Option<&str>) -> Option<String> {
    let mut details = serde_json::from_str::<Value>(raw?).ok()?;
    redact_sensitive_details(&mut details);
    Some(details.to_string())
}

/// Returns the entity display name with share tokens stripped out.
///
/// Share entities are keyed by their share token, so their names are dropped
/// entirely rather than persisted or echoed back to clients.
pub fn sanitize_entity_name(entity_type: &str, value: Option<String>) -> Option<String> {
    if entity_type == "share" {
        return None;
    }
    value
}

pub fn build_audit_presentation(
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<&str>,
) -> Option<AuditPresentation> {
    // Presentation is additive API metadata. Malformed legacy details must degrade to
    // summary/target fallback instead of making the audit entry unreadable.
    let parsed_details = details.and_then(parse_details);
    let summary = Some(summary_message(
        action,
        entity_name,
        parsed_details.as_ref(),
    ));
    let mut target = match action {
        AuditAction::ServerStart | AuditAction::ServerShutdown => Some(server_target()),
        AuditAction::AdminCreateUser
        | AuditAction::AdminForceDeleteUser
        | AuditAction::AdminCreateTeam
        | AuditAction::AdminCreatePolicyGroup
        | AuditAction::AdminArchiveTeam
        | AuditAction::AdminRestoreTeam
        | AuditAction::AdminRevokeUserSessions
        | AuditAction::AdminResetUserPassword
        | AuditAction::AdminResetUserMfa
        | AuditAction::AdminUpdateTeam
        | AuditAction::AdminUpdateUser
        | AuditAction::AdminDeletePolicyGroup
        | AuditAction::AdminMigratePolicyGroupUsers
        | AuditAction::AdminUpdatePolicyGroup
        | AuditAction::AdminCreatePolicy
        | AuditAction::AdminUpdatePolicy
        | AuditAction::AdminDeletePolicy
        | AuditAction::AdminTriggerStorageAction
        | AuditAction::AdminDeleteConfig
        | AuditAction::AdminDeleteShare
        | AuditAction::AdminForceUnlock
        | AuditAction::AdminCleanupExpiredLocks
        | AuditAction::AdminCleanupTasks
        | AuditAction::AdminCreateBlobMaintenanceTask
        | AuditAction::AdminCreateRemoteNode
        | AuditAction::AdminUpdateRemoteNode
        | AuditAction::AdminDeleteRemoteNode
        | AuditAction::AdminTestRemoteNode
        | AuditAction::AdminCreateRemoteNodeEnrollmentToken
        | AuditAction::AdminCreateRemoteStorageTarget
        | AuditAction::AdminUpdateRemoteStorageTarget
        | AuditAction::AdminDeleteRemoteStorageTarget
        | AuditAction::AdminCreateExternalAuthProvider
        | AuditAction::AdminUpdateExternalAuthProvider
        | AuditAction::AdminDeleteExternalAuthProvider
        | AuditAction::AdminTestExternalAuthProvider
        | AuditAction::BatchCopy
        | AuditAction::BatchDelete
        | AuditAction::BatchMove
        | AuditAction::ConfigActionExecute
        | AuditAction::ConfigUpdate
        | AuditAction::FileCopy
        | AuditAction::FileCreate
        | AuditAction::FileDelete
        | AuditAction::FileDownload
        | AuditAction::FileDirectLinkCreate
        | AuditAction::FileEdit
        | AuditAction::FileMove
        | AuditAction::FileRename
        | AuditAction::FileUpload
        | AuditAction::FilePreviewLinkCreate
        | AuditAction::FileWopiOpen
        | AuditAction::FileUploadCancel
        | AuditAction::FileRestore
        | AuditAction::FilePurge
        | AuditAction::FileLock
        | AuditAction::FileUnlock
        | AuditAction::FileVersionRestore
        | AuditAction::FileVersionDelete
        | AuditAction::FolderCopy
        | AuditAction::FolderCreate
        | AuditAction::FolderDelete
        | AuditAction::FolderMove
        | AuditAction::FolderPolicyChange
        | AuditAction::FolderRename
        | AuditAction::FolderRestore
        | AuditAction::FolderPurge
        | AuditAction::FolderLock
        | AuditAction::FolderUnlock
        | AuditAction::PropertySet
        | AuditAction::PropertyDelete
        | AuditAction::ShareBatchDelete
        | AuditAction::ShareCreate
        | AuditAction::ShareDelete
        | AuditAction::ShareUpdate
        | AuditAction::SystemSetup
        | AuditAction::TeamArchive
        | AuditAction::TeamCleanupExpired
        | AuditAction::TeamCreate
        | AuditAction::TeamMemberAdd
        | AuditAction::TeamMemberRemove
        | AuditAction::TeamMemberUpdate
        | AuditAction::TeamRestore
        | AuditAction::TeamUpdate
        | AuditAction::TaskRetry
        | AuditAction::TaskCancelRequested
        | AuditAction::ArchiveCompress
        | AuditAction::ArchiveExtract
        | AuditAction::ArchiveDownload
        | AuditAction::OfflineDownload
        | AuditAction::TrashPurgeAll
        | AuditAction::RemoteEnrollmentRedeem
        | AuditAction::RemoteEnrollmentAck
        | AuditAction::UserRevokeOtherSessions
        | AuditAction::UserRevokeSession
        | AuditAction::UserUpdatePreferences
        | AuditAction::UserUpdateProfile
        | AuditAction::UserUploadAvatar
        | AuditAction::UserSetAvatarSource
        | AuditAction::UserUpdateWopiInfo
        | AuditAction::WebdavAccountCreate
        | AuditAction::WebdavAccountDelete
        | AuditAction::WebdavAccountToggle
        | AuditAction::WebdavAccountAccessModeUpdate
        | AuditAction::WebdavAccountUpdate
        | AuditAction::TeamWebdavAccountCreate
        | AuditAction::TeamWebdavAccountDelete
        | AuditAction::TeamWebdavAccountToggle
        | AuditAction::TeamWebdavAccountAccessModeUpdate
        | AuditAction::TeamWebdavAccountUpdate
        | AuditAction::UserChangePassword
        | AuditAction::UserConfirmPasswordReset
        | AuditAction::UserConfirmEmailChange
        | AuditAction::UserConfirmRegistration
        | AuditAction::UserLogin
        | AuditAction::UserLogout
        | AuditAction::UserMfaEnable
        | AuditAction::UserMfaDisable
        | AuditAction::UserMfaRecoveryCodesRegenerate
        | AuditAction::UserMfaEmailCodeSend
        | AuditAction::UserMfaChallengeSuccess
        | AuditAction::UserMfaChallengeFailed
        | AuditAction::UserPasskeyDelete
        | AuditAction::UserPasskeyLogin
        | AuditAction::UserPasskeyRegister
        | AuditAction::UserPasskeyRename
        | AuditAction::UserExternalAuthLogin
        | AuditAction::UserExternalAuthLink
        | AuditAction::UserExternalAuthUnlink
        | AuditAction::UserRefreshTokenReuseDetected
        | AuditAction::UserRequestEmailChange
        | AuditAction::UserRequestPasswordReset
        | AuditAction::UserRegister
        | AuditAction::UserResendEmailChange
        | AuditAction::UserResendRegistration
        | AuditAction::UserAddressTakenNoticed
        | AuditAction::FollowerBindingSync
        | AuditAction::FollowerObjectRead
        | AuditAction::FollowerObjectWrite
        | AuditAction::FollowerObjectDelete
        | AuditAction::FollowerObjectCompose
        | AuditAction::FollowerStorageTargetCreate
        | AuditAction::FollowerStorageTargetUpdate
        | AuditAction::FollowerStorageTargetDelete
        | AuditAction::MailSend
        | AuditAction::MailDeliveryFailed
        | AuditAction::AdminCreateInvitation
        | AuditAction::AdminRevokeInvitation
        | AuditAction::TagCreate
        | AuditAction::TagUpdate
        | AuditAction::TagDelete
        | AuditAction::TagAttach
        | AuditAction::TagDetach
        | AuditAction::RemoteNodeConnected
        | AuditAction::RemoteNodeGracefulDisconnect
        | AuditAction::RemoteNodeUnexpectedDisconnect
        | AuditAction::RemoteNodeHeartbeatTimeout
        | AuditAction::AdminCreateStoragePolicyForcedPurgeTask
        | AuditAction::FolderIconChange
        | AuditAction::AdminWorkspaceInspect
        | AuditAction::AdminFileDownload
        | AuditAction::AdminRevisionDownload
        | AuditAction::UserReverify
        | AuditAction::UserPasskeyCounterRegression => {
            target_message(entity_type, entity_id, entity_name)
        }
    };
    if matches!(
        action,
        AuditAction::AdminWorkspaceInspect
            | AuditAction::AdminFileDownload
            | AuditAction::AdminRevisionDownload
    ) && let Some(target) = &mut target
    {
        target
            .params
            .insert("display_identity".to_string(), Value::Bool(true));
    }
    let detail = detail_message(action, parsed_details.as_ref());

    Some(AuditPresentation {
        summary,
        target,
        detail,
    })
}

fn parse_details(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

fn summary_message(
    action: AuditAction,
    entity_name: Option<&str>,
    details: Option<&Value>,
) -> AuditPresentationMessage {
    let mut params = BTreeMap::new();
    if let Some(name) = entity_name {
        params.insert("name".to_string(), Value::String(name.to_string()));
    }

    match action {
        AuditAction::ConfigUpdate | AuditAction::AdminDeleteConfig => {
            if let Some(name) = entity_name {
                params.insert("key".to_string(), Value::String(name.to_string()));
            }
        }
        AuditAction::TeamMemberAdd
        | AuditAction::TeamMemberRemove
        | AuditAction::TeamMemberUpdate => {
            copy_string_param(details, &mut params, "member_username");
        }
        AuditAction::AdminCreateUser
        | AuditAction::AdminForceDeleteUser
        | AuditAction::AdminCreateTeam
        | AuditAction::AdminCreatePolicyGroup
        | AuditAction::AdminArchiveTeam
        | AuditAction::AdminRestoreTeam
        | AuditAction::AdminRevokeUserSessions
        | AuditAction::AdminResetUserPassword
        | AuditAction::AdminResetUserMfa
        | AuditAction::AdminUpdateTeam
        | AuditAction::AdminUpdateUser
        | AuditAction::AdminDeletePolicyGroup
        | AuditAction::AdminMigratePolicyGroupUsers
        | AuditAction::AdminUpdatePolicyGroup
        | AuditAction::AdminCreatePolicy
        | AuditAction::AdminUpdatePolicy
        | AuditAction::AdminDeletePolicy
        | AuditAction::AdminTriggerStorageAction
        | AuditAction::AdminDeleteShare
        | AuditAction::AdminForceUnlock
        | AuditAction::AdminCleanupExpiredLocks
        | AuditAction::AdminCleanupTasks
        | AuditAction::AdminCreateBlobMaintenanceTask
        | AuditAction::AdminCreateRemoteNode
        | AuditAction::AdminUpdateRemoteNode
        | AuditAction::AdminDeleteRemoteNode
        | AuditAction::AdminTestRemoteNode
        | AuditAction::AdminCreateRemoteNodeEnrollmentToken
        | AuditAction::AdminCreateRemoteStorageTarget
        | AuditAction::AdminUpdateRemoteStorageTarget
        | AuditAction::AdminDeleteRemoteStorageTarget
        | AuditAction::AdminCreateExternalAuthProvider
        | AuditAction::AdminUpdateExternalAuthProvider
        | AuditAction::AdminDeleteExternalAuthProvider
        | AuditAction::AdminTestExternalAuthProvider
        | AuditAction::BatchCopy
        | AuditAction::BatchDelete
        | AuditAction::BatchMove
        | AuditAction::ConfigActionExecute
        | AuditAction::FileCopy
        | AuditAction::FileCreate
        | AuditAction::FileDelete
        | AuditAction::FileDownload
        | AuditAction::FileDirectLinkCreate
        | AuditAction::FileEdit
        | AuditAction::FileMove
        | AuditAction::FileRename
        | AuditAction::FileUpload
        | AuditAction::FilePreviewLinkCreate
        | AuditAction::FileWopiOpen
        | AuditAction::FileUploadCancel
        | AuditAction::FileRestore
        | AuditAction::FilePurge
        | AuditAction::FileLock
        | AuditAction::FileUnlock
        | AuditAction::FileVersionRestore
        | AuditAction::FileVersionDelete
        | AuditAction::FolderCopy
        | AuditAction::FolderCreate
        | AuditAction::FolderDelete
        | AuditAction::FolderMove
        | AuditAction::FolderPolicyChange
        | AuditAction::FolderRename
        | AuditAction::FolderRestore
        | AuditAction::FolderPurge
        | AuditAction::FolderLock
        | AuditAction::FolderUnlock
        | AuditAction::PropertySet
        | AuditAction::PropertyDelete
        | AuditAction::ShareBatchDelete
        | AuditAction::ShareCreate
        | AuditAction::ShareDelete
        | AuditAction::ShareUpdate
        | AuditAction::SystemSetup
        | AuditAction::ServerStart
        | AuditAction::ServerShutdown
        | AuditAction::TeamArchive
        | AuditAction::TeamCleanupExpired
        | AuditAction::TeamCreate
        | AuditAction::TeamRestore
        | AuditAction::TeamUpdate
        | AuditAction::TaskRetry
        | AuditAction::TaskCancelRequested
        | AuditAction::ArchiveCompress
        | AuditAction::ArchiveExtract
        | AuditAction::ArchiveDownload
        | AuditAction::OfflineDownload
        | AuditAction::TrashPurgeAll
        | AuditAction::RemoteEnrollmentRedeem
        | AuditAction::RemoteEnrollmentAck
        | AuditAction::UserRevokeOtherSessions
        | AuditAction::UserRevokeSession
        | AuditAction::UserUpdatePreferences
        | AuditAction::UserUpdateProfile
        | AuditAction::UserUploadAvatar
        | AuditAction::UserSetAvatarSource
        | AuditAction::UserUpdateWopiInfo
        | AuditAction::WebdavAccountCreate
        | AuditAction::WebdavAccountDelete
        | AuditAction::WebdavAccountToggle
        | AuditAction::WebdavAccountAccessModeUpdate
        | AuditAction::WebdavAccountUpdate
        | AuditAction::TeamWebdavAccountCreate
        | AuditAction::TeamWebdavAccountDelete
        | AuditAction::TeamWebdavAccountToggle
        | AuditAction::TeamWebdavAccountAccessModeUpdate
        | AuditAction::TeamWebdavAccountUpdate
        | AuditAction::UserChangePassword
        | AuditAction::UserConfirmPasswordReset
        | AuditAction::UserConfirmEmailChange
        | AuditAction::UserConfirmRegistration
        | AuditAction::UserLogin
        | AuditAction::UserLogout
        | AuditAction::UserMfaEnable
        | AuditAction::UserMfaDisable
        | AuditAction::UserMfaRecoveryCodesRegenerate
        | AuditAction::UserMfaEmailCodeSend
        | AuditAction::UserMfaChallengeSuccess
        | AuditAction::UserMfaChallengeFailed
        | AuditAction::UserPasskeyDelete
        | AuditAction::UserPasskeyLogin
        | AuditAction::UserPasskeyRegister
        | AuditAction::UserPasskeyRename
        | AuditAction::UserExternalAuthLogin
        | AuditAction::UserExternalAuthLink
        | AuditAction::UserExternalAuthUnlink
        | AuditAction::UserRefreshTokenReuseDetected
        | AuditAction::UserRequestEmailChange
        | AuditAction::UserRequestPasswordReset
        | AuditAction::UserRegister
        | AuditAction::UserResendEmailChange
        | AuditAction::UserResendRegistration
        | AuditAction::UserAddressTakenNoticed
        | AuditAction::FollowerBindingSync
        | AuditAction::FollowerObjectRead
        | AuditAction::FollowerObjectWrite
        | AuditAction::FollowerObjectDelete
        | AuditAction::FollowerObjectCompose
        | AuditAction::FollowerStorageTargetCreate
        | AuditAction::FollowerStorageTargetUpdate
        | AuditAction::FollowerStorageTargetDelete
        | AuditAction::MailSend
        | AuditAction::MailDeliveryFailed
        | AuditAction::AdminCreateInvitation
        | AuditAction::AdminRevokeInvitation
        | AuditAction::TagCreate
        | AuditAction::TagUpdate
        | AuditAction::TagDelete
        | AuditAction::TagAttach
        | AuditAction::TagDetach
        | AuditAction::RemoteNodeConnected
        | AuditAction::RemoteNodeGracefulDisconnect
        | AuditAction::RemoteNodeUnexpectedDisconnect
        | AuditAction::RemoteNodeHeartbeatTimeout
        | AuditAction::AdminCreateStoragePolicyForcedPurgeTask
        | AuditAction::FolderIconChange
        | AuditAction::AdminWorkspaceInspect
        | AuditAction::AdminFileDownload
        | AuditAction::AdminRevisionDownload
        | AuditAction::UserReverify
        | AuditAction::UserPasskeyCounterRegression => {}
    }

    AuditPresentationMessage {
        code: action.as_str().to_string(),
        params,
    }
}

fn target_message(
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
) -> Option<AuditPresentationMessage> {
    if entity_id.is_none() && entity_name.is_none() {
        return None;
    }

    let mut params = BTreeMap::new();
    if let Some(id) = entity_id {
        params.insert("id".to_string(), Value::Number(id.into()));
    }
    if let Some(name) = entity_name {
        params.insert("name".to_string(), Value::String(name.to_string()));
    }

    Some(AuditPresentationMessage {
        code: entity_type.as_str().to_string(),
        params,
    })
}

fn server_target() -> AuditPresentationMessage {
    AuditPresentationMessage {
        code: "server".to_string(),
        params: BTreeMap::new(),
    }
}

/// Build a translated detail message from the current action and sanitized historical payload.
/// Missing or malformed details degrade safely instead of making an audit record unreadable.
fn detail_message(
    action: AuditAction,
    details: Option<&Value>,
) -> Option<AuditPresentationMessage> {
    let details = details?;
    let mut params = BTreeMap::new();

    match action {
        AuditAction::AdminWorkspaceInspect
        | AuditAction::AdminFileDownload
        | AuditAction::AdminRevisionDownload => {
            copy_params(
                details,
                &mut params,
                &[
                    "scope_kind",
                    "target_id",
                    "file_id",
                    "revision_id",
                    "reason",
                    "remark",
                    "result",
                ],
            );
            Some(message("admin_content_access", params))
        }
        AuditAction::ConfigUpdate => {
            copy_param(details, &mut params, "value");
            Some(message("config_value_updated", params))
        }
        AuditAction::ConfigActionExecute => {
            copy_param(details, &mut params, "action");
            copy_param(details, &mut params, "target_email");
            Some(message("config_action_executed", params))
        }
        AuditAction::MailSend => {
            copy_param(details, &mut params, "to_address");
            copy_param(details, &mut params, "template_code");
            copy_param(details, &mut params, "outbox_id");
            Some(message("mail_sent", params))
        }
        AuditAction::MailDeliveryFailed => {
            copy_param(details, &mut params, "to_address");
            copy_param(details, &mut params, "template_code");
            copy_param(details, &mut params, "outbox_id");
            copy_param(details, &mut params, "attempt_count");
            copy_param(details, &mut params, "error");
            Some(message("mail_delivery_failed", params))
        }
        AuditAction::AdminCreateUser => {
            copy_params(
                details,
                &mut params,
                &[
                    "email",
                    "email_verified",
                    "role",
                    "status",
                    "must_change_password",
                    "temporary_password_generated",
                    "storage_quota",
                    "policy_group_id",
                ],
            );
            Some(message("admin_user_created_snapshot", params))
        }
        AuditAction::AdminUpdateUser => {
            copy_params(
                details,
                &mut params,
                &[
                    "changed_fields",
                    "email_verified",
                    "role",
                    "status",
                    "must_change_password",
                    "storage_quota",
                    "policy_group_id",
                    "previous_email_verified",
                    "previous_role",
                    "previous_status",
                    "previous_must_change_password",
                    "previous_storage_quota",
                    "previous_policy_group_id",
                ],
            );
            Some(message("admin_user_updated_diff", params))
        }
        AuditAction::AdminForceDeleteUser => {
            copy_params(
                details,
                &mut params,
                &[
                    "file_count",
                    "folder_count",
                    "share_count",
                    "webdav_account_count",
                    "upload_session_count",
                    "lock_count",
                ],
            );
            Some(message("admin_force_delete_user_finished", params))
        }
        AuditAction::AdminCreatePolicy
        | AuditAction::AdminUpdatePolicy
        | AuditAction::AdminDeletePolicy => {
            copy_param_with_legacy_key(details, &mut params, "connector_id", "driver_type");
            copy_params(
                details,
                &mut params,
                &[
                    "remote_node_id",
                    "max_file_size",
                    "chunk_size",
                    "is_default",
                ],
            );
            Some(message("storage_policy_snapshot", params))
        }
        AuditAction::AdminTriggerStorageAction => {
            copy_param_with_legacy_key(details, &mut params, "connector_id", "driver_type");
            copy_params(
                details,
                &mut params,
                &["action", "used_draft_values", "mutates_remote_state"],
            );
            Some(message("storage_policy_action_triggered", params))
        }
        AuditAction::AdminCreateStoragePolicyForcedPurgeTask => {
            copy_params(details, &mut params, &["task_id", "impact_digest"]);
            Some(message("storage_policy_forced_purge_task_created", params))
        }
        AuditAction::AdminCreatePolicyGroup
        | AuditAction::AdminUpdatePolicyGroup
        | AuditAction::AdminDeletePolicyGroup => {
            copy_params(
                details,
                &mut params,
                &["is_default", "is_enabled", "rule_count", "target_count"],
            );
            Some(message("policy_group_snapshot", params))
        }
        AuditAction::AdminMigratePolicyGroupUsers => {
            copy_params(
                details,
                &mut params,
                &[
                    "source_group_id",
                    "source_group_name",
                    "target_group_id",
                    "target_group_name",
                    "affected_users",
                    "affected_teams",
                    "migrated_assignments",
                ],
            );
            Some(message("policy_group_migration_finished", params))
        }
        AuditAction::AdminCreateTeam
        | AuditAction::AdminUpdateTeam
        | AuditAction::AdminArchiveTeam
        | AuditAction::AdminRestoreTeam
        | AuditAction::TeamCreate
        | AuditAction::TeamUpdate
        | AuditAction::TeamArchive
        | AuditAction::TeamRestore => {
            copy_params(
                details,
                &mut params,
                &[
                    "description",
                    "member_count",
                    "storage_quota",
                    "policy_group_id",
                    "archived_at",
                    "actor_role",
                ],
            );
            Some(message("team_snapshot", params))
        }
        AuditAction::TeamCleanupExpired => {
            copy_params(details, &mut params, &["archived_at", "retention_days"]);
            Some(message("team_cleanup_expired_finished", params))
        }
        AuditAction::TeamMemberAdd => {
            copy_param(details, &mut params, "member_user_id");
            copy_param(details, &mut params, "member_username");
            copy_param(details, &mut params, "role");
            copy_param(details, &mut params, "actor_role");
            Some(message("team_member_added", params))
        }
        AuditAction::TeamMemberUpdate => {
            copy_param(details, &mut params, "member_user_id");
            copy_param(details, &mut params, "member_username");
            copy_param(details, &mut params, "previous_role");
            copy_param(details, &mut params, "next_role");
            copy_param(details, &mut params, "actor_role");
            Some(message("team_member_updated", params))
        }
        AuditAction::TeamMemberRemove => {
            copy_param(details, &mut params, "member_user_id");
            copy_param(details, &mut params, "member_username");
            copy_param(details, &mut params, "removed_role");
            copy_param(details, &mut params, "actor_role");
            Some(message("team_member_removed", params))
        }
        AuditAction::UserRevokeSession => {
            copy_params(details, &mut params, &["session_id", "revoked_current"]);
            Some(message("auth_session_revoked", params))
        }
        AuditAction::UserRevokeOtherSessions => {
            copy_params(
                details,
                &mut params,
                &["session_id", "removed", "revoked_current"],
            );
            Some(message("other_auth_sessions_revoked", params))
        }
        AuditAction::UserUpdateProfile => {
            copy_param(details, &mut params, "display_name");
            Some(message("user_profile_updated", params))
        }
        AuditAction::UserUpdatePreferences => {
            copy_params(
                details,
                &mut params,
                &[
                    "changed_fields",
                    "custom_upsert_count",
                    "custom_remove_count",
                ],
            );
            Some(message("user_preferences_updated", params))
        }
        AuditAction::UserUploadAvatar => {
            copy_params(details, &mut params, &["source", "version"]);
            Some(message("user_avatar_uploaded", params))
        }
        AuditAction::UserSetAvatarSource => {
            copy_param(details, &mut params, "source");
            Some(message("user_avatar_source_changed", params))
        }
        AuditAction::UserLogin => {
            copy_param(details, &mut params, "mfa_required");
            if details
                .get("mfa_required")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                Some(message("user_login_mfa_required", params))
            } else {
                copy_param(details, &mut params, "password_change_required");
                Some(message("user_login_completed", params))
            }
        }
        AuditAction::UserMfaChallengeSuccess => {
            copy_params(
                details,
                &mut params,
                &[
                    "method",
                    "flow_id",
                    "attempt_count",
                    "password_change_required",
                ],
            );
            Some(message("mfa_challenge_completed", params))
        }
        AuditAction::UserMfaChallengeFailed => {
            copy_params(
                details,
                &mut params,
                &["method", "flow_id", "attempt_count", "failure_reason"],
            );
            Some(message("mfa_challenge_failed", params))
        }
        AuditAction::UserMfaEnable
        | AuditAction::UserMfaDisable
        | AuditAction::UserMfaRecoveryCodesRegenerate
        | AuditAction::AdminResetUserMfa => {
            copy_params(
                details,
                &mut params,
                &[
                    "method",
                    "factor_id",
                    "factor_name",
                    "factor_count",
                    "recovery_code_count",
                ],
            );
            Some(message("mfa_management_changed", params))
        }
        AuditAction::UserMfaEmailCodeSend => {
            copy_params(
                details,
                &mut params,
                &["method", "flow_id", "expires_in", "resend_after"],
            );
            Some(message("mfa_email_code_sent", params))
        }
        AuditAction::UserPasskeyRegister | AuditAction::UserPasskeyDelete => {
            copy_params(
                details,
                &mut params,
                &[
                    "passkey_id",
                    "name",
                    "backup_eligible",
                    "backed_up",
                    "sign_count",
                    "last_used_at",
                ],
            );
            Some(message("passkey_snapshot", params))
        }
        AuditAction::UserPasskeyRename => {
            copy_params(
                details,
                &mut params,
                &[
                    "passkey_id",
                    "previous_name",
                    "next_name",
                    "backup_eligible",
                    "backed_up",
                ],
            );
            Some(message("passkey_renamed", params))
        }
        AuditAction::UserPasskeyLogin => {
            copy_params(
                details,
                &mut params,
                &["passkey_id", "name", "password_change_required"],
            );
            Some(message("passkey_login_completed", params))
        }
        AuditAction::UserPasskeyCounterRegression => {
            copy_params(details, &mut params, &["passkey_id", "name", "sign_count"]);
            Some(message("passkey_counter_regression", params))
        }
        AuditAction::UserReverify => {
            copy_params(details, &mut params, &["method", "passkey_id"]);
            Some(message("reverify_completed", params))
        }
        AuditAction::AdminCreateRemoteNode
        | AuditAction::AdminUpdateRemoteNode
        | AuditAction::AdminDeleteRemoteNode => {
            copy_params(
                details,
                &mut params,
                &["base_url", "is_enabled", "enrollment_status"],
            );
            Some(message("remote_node_snapshot", params))
        }
        AuditAction::AdminTestRemoteNode => {
            copy_params(
                details,
                &mut params,
                &[
                    "base_url",
                    "is_enabled",
                    "enrollment_status",
                    "success",
                    "protocol_version",
                    "server_version",
                    "supports_list",
                    "supports_range_read",
                    "supports_stream_upload",
                    "supports_capacity",
                ],
            );
            let code = if details.get("success").is_some() {
                "remote_node_connection_tested"
            } else {
                "remote_node_snapshot"
            };
            Some(message(code, params))
        }
        AuditAction::AdminCreateRemoteNodeEnrollmentToken => {
            copy_param(details, &mut params, "expires_at");
            Some(message("remote_node_enrollment_token_created", params))
        }
        AuditAction::AdminCreateRemoteStorageTarget
        | AuditAction::AdminUpdateRemoteStorageTarget
        | AuditAction::AdminDeleteRemoteStorageTarget => {
            copy_params(details, &mut params, &["target_key", "driver_type"]);
            Some(message("remote_storage_target_snapshot", params))
        }
        AuditAction::AdminCreateExternalAuthProvider
        | AuditAction::AdminUpdateExternalAuthProvider
        | AuditAction::AdminDeleteExternalAuthProvider => {
            copy_params(
                details,
                &mut params,
                &["key", "issuer_url", "enabled", "auto_provision_enabled"],
            );
            Some(message("external_auth_provider_snapshot", params))
        }
        AuditAction::AdminTestExternalAuthProvider => {
            copy_params(
                details,
                &mut params,
                &["provider_kind", "key", "success", "issuer_url", "enabled"],
            );
            Some(message("external_auth_provider_tested", params))
        }
        AuditAction::UserExternalAuthLogin | AuditAction::UserExternalAuthLink => {
            copy_params(
                details,
                &mut params,
                &[
                    "provider_key",
                    "issuer",
                    "subject",
                    "linked",
                    "auto_provisioned",
                ],
            );
            let code = match action {
                AuditAction::UserExternalAuthLink => "external_auth_linked",
                AuditAction::AdminCreateUser
                | AuditAction::AdminForceDeleteUser
                | AuditAction::AdminCreateTeam
                | AuditAction::AdminCreatePolicyGroup
                | AuditAction::AdminArchiveTeam
                | AuditAction::AdminRestoreTeam
                | AuditAction::AdminRevokeUserSessions
                | AuditAction::AdminResetUserPassword
                | AuditAction::AdminResetUserMfa
                | AuditAction::AdminUpdateTeam
                | AuditAction::AdminUpdateUser
                | AuditAction::AdminDeletePolicyGroup
                | AuditAction::AdminMigratePolicyGroupUsers
                | AuditAction::AdminUpdatePolicyGroup
                | AuditAction::AdminCreatePolicy
                | AuditAction::AdminUpdatePolicy
                | AuditAction::AdminDeletePolicy
                | AuditAction::AdminTriggerStorageAction
                | AuditAction::AdminDeleteConfig
                | AuditAction::AdminDeleteShare
                | AuditAction::AdminForceUnlock
                | AuditAction::AdminCleanupExpiredLocks
                | AuditAction::AdminCleanupTasks
                | AuditAction::AdminCreateBlobMaintenanceTask
                | AuditAction::AdminCreateRemoteNode
                | AuditAction::AdminUpdateRemoteNode
                | AuditAction::AdminDeleteRemoteNode
                | AuditAction::AdminTestRemoteNode
                | AuditAction::AdminCreateRemoteNodeEnrollmentToken
                | AuditAction::AdminCreateRemoteStorageTarget
                | AuditAction::AdminUpdateRemoteStorageTarget
                | AuditAction::AdminDeleteRemoteStorageTarget
                | AuditAction::AdminCreateExternalAuthProvider
                | AuditAction::AdminUpdateExternalAuthProvider
                | AuditAction::AdminDeleteExternalAuthProvider
                | AuditAction::AdminTestExternalAuthProvider
                | AuditAction::BatchCopy
                | AuditAction::BatchDelete
                | AuditAction::BatchMove
                | AuditAction::ConfigActionExecute
                | AuditAction::ConfigUpdate
                | AuditAction::FileCopy
                | AuditAction::FileCreate
                | AuditAction::FileDelete
                | AuditAction::FileDownload
                | AuditAction::FileDirectLinkCreate
                | AuditAction::FileEdit
                | AuditAction::FileMove
                | AuditAction::FileRename
                | AuditAction::FileUpload
                | AuditAction::FilePreviewLinkCreate
                | AuditAction::FileWopiOpen
                | AuditAction::FileUploadCancel
                | AuditAction::FileRestore
                | AuditAction::FilePurge
                | AuditAction::FileLock
                | AuditAction::FileUnlock
                | AuditAction::FileVersionRestore
                | AuditAction::FileVersionDelete
                | AuditAction::FolderCopy
                | AuditAction::FolderCreate
                | AuditAction::FolderDelete
                | AuditAction::FolderMove
                | AuditAction::FolderPolicyChange
                | AuditAction::FolderRename
                | AuditAction::FolderRestore
                | AuditAction::FolderPurge
                | AuditAction::FolderLock
                | AuditAction::FolderUnlock
                | AuditAction::PropertySet
                | AuditAction::PropertyDelete
                | AuditAction::ShareBatchDelete
                | AuditAction::ShareCreate
                | AuditAction::ShareDelete
                | AuditAction::ShareUpdate
                | AuditAction::SystemSetup
                | AuditAction::ServerStart
                | AuditAction::ServerShutdown
                | AuditAction::TeamArchive
                | AuditAction::TeamCleanupExpired
                | AuditAction::TeamCreate
                | AuditAction::TeamMemberAdd
                | AuditAction::TeamMemberRemove
                | AuditAction::TeamMemberUpdate
                | AuditAction::TeamRestore
                | AuditAction::TeamUpdate
                | AuditAction::TaskRetry
                | AuditAction::TaskCancelRequested
                | AuditAction::ArchiveCompress
                | AuditAction::ArchiveExtract
                | AuditAction::ArchiveDownload
                | AuditAction::OfflineDownload
                | AuditAction::TrashPurgeAll
                | AuditAction::RemoteEnrollmentRedeem
                | AuditAction::RemoteEnrollmentAck
                | AuditAction::UserRevokeOtherSessions
                | AuditAction::UserRevokeSession
                | AuditAction::UserUpdatePreferences
                | AuditAction::UserUpdateProfile
                | AuditAction::UserUploadAvatar
                | AuditAction::UserSetAvatarSource
                | AuditAction::UserUpdateWopiInfo
                | AuditAction::WebdavAccountCreate
                | AuditAction::WebdavAccountDelete
                | AuditAction::WebdavAccountToggle
                | AuditAction::WebdavAccountAccessModeUpdate
                | AuditAction::WebdavAccountUpdate
                | AuditAction::TeamWebdavAccountCreate
                | AuditAction::TeamWebdavAccountDelete
                | AuditAction::TeamWebdavAccountToggle
                | AuditAction::TeamWebdavAccountAccessModeUpdate
                | AuditAction::TeamWebdavAccountUpdate
                | AuditAction::UserChangePassword
                | AuditAction::UserConfirmPasswordReset
                | AuditAction::UserConfirmEmailChange
                | AuditAction::UserConfirmRegistration
                | AuditAction::UserLogin
                | AuditAction::UserLogout
                | AuditAction::UserMfaEnable
                | AuditAction::UserMfaDisable
                | AuditAction::UserMfaRecoveryCodesRegenerate
                | AuditAction::UserMfaEmailCodeSend
                | AuditAction::UserMfaChallengeSuccess
                | AuditAction::UserMfaChallengeFailed
                | AuditAction::UserPasskeyDelete
                | AuditAction::UserPasskeyLogin
                | AuditAction::UserPasskeyRegister
                | AuditAction::UserPasskeyRename
                | AuditAction::UserExternalAuthLogin
                | AuditAction::UserExternalAuthUnlink
                | AuditAction::UserRefreshTokenReuseDetected
                | AuditAction::UserRequestEmailChange
                | AuditAction::UserRequestPasswordReset
                | AuditAction::UserRegister
                | AuditAction::UserResendEmailChange
                | AuditAction::UserResendRegistration
                | AuditAction::UserAddressTakenNoticed
                | AuditAction::FollowerBindingSync
                | AuditAction::FollowerObjectRead
                | AuditAction::FollowerObjectWrite
                | AuditAction::FollowerObjectDelete
                | AuditAction::FollowerObjectCompose
                | AuditAction::FollowerStorageTargetCreate
                | AuditAction::FollowerStorageTargetUpdate
                | AuditAction::FollowerStorageTargetDelete
                | AuditAction::MailSend
                | AuditAction::MailDeliveryFailed
                | AuditAction::AdminCreateInvitation
                | AuditAction::AdminRevokeInvitation
                | AuditAction::TagCreate
                | AuditAction::TagUpdate
                | AuditAction::TagDelete
                | AuditAction::TagAttach
                | AuditAction::TagDetach
                | AuditAction::RemoteNodeConnected
                | AuditAction::RemoteNodeGracefulDisconnect
                | AuditAction::RemoteNodeUnexpectedDisconnect
                | AuditAction::RemoteNodeHeartbeatTimeout
                | AuditAction::AdminCreateStoragePolicyForcedPurgeTask
                | AuditAction::FolderIconChange
                | AuditAction::AdminWorkspaceInspect
                | AuditAction::AdminFileDownload
                | AuditAction::AdminRevisionDownload
                | AuditAction::UserReverify
                | AuditAction::UserPasskeyCounterRegression => "external_auth_login_completed",
            };
            Some(message(code, params))
        }
        AuditAction::UserExternalAuthUnlink => {
            copy_params(details, &mut params, &["provider_key", "issuer", "subject"]);
            Some(message("external_auth_unlinked", params))
        }
        AuditAction::UserUpdateWopiInfo => {
            copy_params(
                details,
                &mut params,
                &["file_id", "app_key", "user_info_len"],
            );
            Some(message("wopi_user_info_updated", params))
        }
        AuditAction::WebdavAccountToggle => {
            copy_param(details, &mut params, "is_active");
            Some(message("webdav_account_status_changed", params))
        }
        AuditAction::WebdavAccountAccessModeUpdate => {
            copy_string_param(Some(details), &mut params, "access_mode");
            Some(message("webdav_account_access_mode_changed", params))
        }
        AuditAction::WebdavAccountUpdate => {
            copy_params(
                details,
                &mut params,
                &[
                    "old_root_folder_id",
                    "old_root_folder_path",
                    "new_root_folder_id",
                    "new_root_folder_path",
                    "old_access_mode",
                    "new_access_mode",
                    "old_is_active",
                    "new_is_active",
                ],
            );
            Some(message("webdav_account_updated", params))
        }
        AuditAction::WebdavAccountCreate | AuditAction::WebdavAccountDelete => {
            copy_params(
                details,
                &mut params,
                &["username", "root_folder_id", "is_active"],
            );
            Some(message("webdav_account_changed", params))
        }
        AuditAction::TeamWebdavAccountToggle => {
            copy_params(details, &mut params, &["team_id", "is_active"]);
            Some(message("team_webdav_account_status_changed", params))
        }
        AuditAction::TeamWebdavAccountAccessModeUpdate => {
            copy_params(details, &mut params, &["team_id"]);
            copy_string_param(Some(details), &mut params, "access_mode");
            Some(message("team_webdav_account_access_mode_changed", params))
        }
        AuditAction::TeamWebdavAccountUpdate => {
            copy_params(
                details,
                &mut params,
                &[
                    "team_id",
                    "old_root_folder_id",
                    "old_root_folder_path",
                    "new_root_folder_id",
                    "new_root_folder_path",
                    "old_access_mode",
                    "new_access_mode",
                    "old_is_active",
                    "new_is_active",
                ],
            );
            Some(message("team_webdav_account_updated", params))
        }
        AuditAction::TeamWebdavAccountCreate | AuditAction::TeamWebdavAccountDelete => {
            copy_params(
                details,
                &mut params,
                &["username", "team_id", "root_folder_id", "is_active"],
            );
            Some(message("team_webdav_account_changed", params))
        }
        AuditAction::AdminForceUnlock => {
            copy_params(details, &mut params, &["entity_type", "entity_id"]);
            Some(message("resource_force_unlocked", params))
        }
        AuditAction::AdminCreateBlobMaintenanceTask => {
            copy_param(details, &mut params, "action");
            if let Some(count) = array_len_value(details, "blob_ids") {
                params.insert("blob_count".to_string(), count);
            }
            Some(message("blob_maintenance_task_created", params))
        }
        AuditAction::AdminCleanupExpiredLocks => {
            copy_param(details, &mut params, "removed");
            Some(message("locks_cleanup_finished", params))
        }
        AuditAction::AdminCleanupTasks => {
            copy_param(details, &mut params, "removed");
            copy_param(details, &mut params, "finished_before");
            copy_param(details, &mut params, "kind");
            copy_param(details, &mut params, "status");
            Some(message("tasks_cleanup_finished", params))
        }
        AuditAction::TaskCancelRequested => Some(message("task_cancel_requested", params)),
        AuditAction::TaskRetry => {
            copy_param(details, &mut params, "kind");
            copy_param(details, &mut params, "previous_attempt_count");
            Some(message("task_retry_scheduled", params))
        }
        AuditAction::FileUploadCancel => {
            copy_param(details, &mut params, "upload_id");
            Some(message("upload_cancelled", params))
        }
        AuditAction::FileDelete
        | AuditAction::FileDownload
        | AuditAction::FileCreate
        | AuditAction::FileEdit
        | AuditAction::FileUpload
        | AuditAction::FileLock
        | AuditAction::FileUnlock
        | AuditAction::FileRestore
        | AuditAction::FilePurge => {
            copy_params(details, &mut params, &["folder_id", "path", "team_id"]);
            Some(message("file_location", params))
        }
        AuditAction::FileMove | AuditAction::FileRename | AuditAction::FileCopy => {
            copy_params(
                details,
                &mut params,
                &[
                    "source_folder_id",
                    "source_path",
                    "target_folder_id",
                    "target_path",
                    "previous_name",
                    "next_name",
                    "team_id",
                ],
            );
            Some(message("file_transfer", params))
        }
        AuditAction::FileDirectLinkCreate | AuditAction::FilePreviewLinkCreate => {
            copy_param(details, &mut params, "source");
            copy_param(details, &mut params, "app_key");
            Some(message("file_access_token_created", params))
        }
        AuditAction::FileVersionRestore | AuditAction::FileVersionDelete => {
            copy_param(details, &mut params, "version_id");
            Some(message("file_version_changed", params))
        }
        AuditAction::FolderPolicyChange => {
            copy_param(details, &mut params, "previous_policy_id");
            copy_param(details, &mut params, "policy_id");
            Some(message("folder_policy_changed", params))
        }
        AuditAction::FolderIconChange => {
            copy_params(
                details,
                &mut params,
                &["previous_kind", "previous_key", "kind", "key"],
            );
            Some(message("folder_icon_changed", params))
        }
        AuditAction::FolderCreate
        | AuditAction::FolderDelete
        | AuditAction::FolderLock
        | AuditAction::FolderUnlock
        | AuditAction::FolderRestore
        | AuditAction::FolderPurge => {
            copy_params(details, &mut params, &["parent_id", "path", "team_id"]);
            Some(message("folder_location", params))
        }
        AuditAction::FolderMove | AuditAction::FolderRename | AuditAction::FolderCopy => {
            copy_params(
                details,
                &mut params,
                &[
                    "source_parent_id",
                    "source_path",
                    "target_parent_id",
                    "target_path",
                    "previous_name",
                    "next_name",
                    "team_id",
                ],
            );
            Some(message("folder_transfer", params))
        }
        AuditAction::BatchDelete => {
            copy_param(details, &mut params, "succeeded");
            copy_param(details, &mut params, "failed");
            Some(message("batch_delete_finished", params))
        }
        AuditAction::BatchCopy | AuditAction::BatchMove => {
            copy_param(details, &mut params, "target_folder_id");
            copy_param(details, &mut params, "succeeded");
            copy_param(details, &mut params, "failed");
            Some(message("batch_transfer_finished", params))
        }
        AuditAction::ShareBatchDelete => {
            copy_param(details, &mut params, "succeeded");
            copy_param(details, &mut params, "failed");
            Some(message("share_batch_delete_finished", params))
        }
        AuditAction::ShareCreate | AuditAction::ShareDelete | AuditAction::AdminDeleteShare => {
            copy_params(
                details,
                &mut params,
                &[
                    "token",
                    "target_type",
                    "target_id",
                    "team_id",
                    "has_password",
                    "expires_at",
                    "max_downloads",
                ],
            );
            let code = match action {
                AuditAction::ShareCreate => "share_created",
                AuditAction::AdminCreateUser
                | AuditAction::AdminForceDeleteUser
                | AuditAction::AdminCreateTeam
                | AuditAction::AdminCreatePolicyGroup
                | AuditAction::AdminArchiveTeam
                | AuditAction::AdminRestoreTeam
                | AuditAction::AdminRevokeUserSessions
                | AuditAction::AdminResetUserPassword
                | AuditAction::AdminResetUserMfa
                | AuditAction::AdminUpdateTeam
                | AuditAction::AdminUpdateUser
                | AuditAction::AdminDeletePolicyGroup
                | AuditAction::AdminMigratePolicyGroupUsers
                | AuditAction::AdminUpdatePolicyGroup
                | AuditAction::AdminCreatePolicy
                | AuditAction::AdminUpdatePolicy
                | AuditAction::AdminDeletePolicy
                | AuditAction::AdminTriggerStorageAction
                | AuditAction::AdminDeleteConfig
                | AuditAction::AdminDeleteShare
                | AuditAction::AdminForceUnlock
                | AuditAction::AdminCleanupExpiredLocks
                | AuditAction::AdminCleanupTasks
                | AuditAction::AdminCreateBlobMaintenanceTask
                | AuditAction::AdminCreateRemoteNode
                | AuditAction::AdminUpdateRemoteNode
                | AuditAction::AdminDeleteRemoteNode
                | AuditAction::AdminTestRemoteNode
                | AuditAction::AdminCreateRemoteNodeEnrollmentToken
                | AuditAction::AdminCreateRemoteStorageTarget
                | AuditAction::AdminUpdateRemoteStorageTarget
                | AuditAction::AdminDeleteRemoteStorageTarget
                | AuditAction::AdminCreateExternalAuthProvider
                | AuditAction::AdminUpdateExternalAuthProvider
                | AuditAction::AdminDeleteExternalAuthProvider
                | AuditAction::AdminTestExternalAuthProvider
                | AuditAction::BatchCopy
                | AuditAction::BatchDelete
                | AuditAction::BatchMove
                | AuditAction::ConfigActionExecute
                | AuditAction::ConfigUpdate
                | AuditAction::FileCopy
                | AuditAction::FileCreate
                | AuditAction::FileDelete
                | AuditAction::FileDownload
                | AuditAction::FileDirectLinkCreate
                | AuditAction::FileEdit
                | AuditAction::FileMove
                | AuditAction::FileRename
                | AuditAction::FileUpload
                | AuditAction::FilePreviewLinkCreate
                | AuditAction::FileWopiOpen
                | AuditAction::FileUploadCancel
                | AuditAction::FileRestore
                | AuditAction::FilePurge
                | AuditAction::FileLock
                | AuditAction::FileUnlock
                | AuditAction::FileVersionRestore
                | AuditAction::FileVersionDelete
                | AuditAction::FolderCopy
                | AuditAction::FolderCreate
                | AuditAction::FolderDelete
                | AuditAction::FolderMove
                | AuditAction::FolderPolicyChange
                | AuditAction::FolderRename
                | AuditAction::FolderRestore
                | AuditAction::FolderPurge
                | AuditAction::FolderLock
                | AuditAction::FolderUnlock
                | AuditAction::PropertySet
                | AuditAction::PropertyDelete
                | AuditAction::ShareBatchDelete
                | AuditAction::ShareDelete
                | AuditAction::ShareUpdate
                | AuditAction::SystemSetup
                | AuditAction::ServerStart
                | AuditAction::ServerShutdown
                | AuditAction::TeamArchive
                | AuditAction::TeamCleanupExpired
                | AuditAction::TeamCreate
                | AuditAction::TeamMemberAdd
                | AuditAction::TeamMemberRemove
                | AuditAction::TeamMemberUpdate
                | AuditAction::TeamRestore
                | AuditAction::TeamUpdate
                | AuditAction::TaskRetry
                | AuditAction::TaskCancelRequested
                | AuditAction::ArchiveCompress
                | AuditAction::ArchiveExtract
                | AuditAction::ArchiveDownload
                | AuditAction::OfflineDownload
                | AuditAction::TrashPurgeAll
                | AuditAction::RemoteEnrollmentRedeem
                | AuditAction::RemoteEnrollmentAck
                | AuditAction::UserRevokeOtherSessions
                | AuditAction::UserRevokeSession
                | AuditAction::UserUpdatePreferences
                | AuditAction::UserUpdateProfile
                | AuditAction::UserUploadAvatar
                | AuditAction::UserSetAvatarSource
                | AuditAction::UserUpdateWopiInfo
                | AuditAction::WebdavAccountCreate
                | AuditAction::WebdavAccountDelete
                | AuditAction::WebdavAccountToggle
                | AuditAction::WebdavAccountAccessModeUpdate
                | AuditAction::WebdavAccountUpdate
                | AuditAction::TeamWebdavAccountCreate
                | AuditAction::TeamWebdavAccountDelete
                | AuditAction::TeamWebdavAccountToggle
                | AuditAction::TeamWebdavAccountAccessModeUpdate
                | AuditAction::TeamWebdavAccountUpdate
                | AuditAction::UserChangePassword
                | AuditAction::UserConfirmPasswordReset
                | AuditAction::UserConfirmEmailChange
                | AuditAction::UserConfirmRegistration
                | AuditAction::UserLogin
                | AuditAction::UserLogout
                | AuditAction::UserMfaEnable
                | AuditAction::UserMfaDisable
                | AuditAction::UserMfaRecoveryCodesRegenerate
                | AuditAction::UserMfaEmailCodeSend
                | AuditAction::UserMfaChallengeSuccess
                | AuditAction::UserMfaChallengeFailed
                | AuditAction::UserPasskeyDelete
                | AuditAction::UserPasskeyLogin
                | AuditAction::UserPasskeyRegister
                | AuditAction::UserPasskeyRename
                | AuditAction::UserExternalAuthLogin
                | AuditAction::UserExternalAuthLink
                | AuditAction::UserExternalAuthUnlink
                | AuditAction::UserRefreshTokenReuseDetected
                | AuditAction::UserRequestEmailChange
                | AuditAction::UserRequestPasswordReset
                | AuditAction::UserRegister
                | AuditAction::UserResendEmailChange
                | AuditAction::UserResendRegistration
                | AuditAction::UserAddressTakenNoticed
                | AuditAction::FollowerBindingSync
                | AuditAction::FollowerObjectRead
                | AuditAction::FollowerObjectWrite
                | AuditAction::FollowerObjectDelete
                | AuditAction::FollowerObjectCompose
                | AuditAction::FollowerStorageTargetCreate
                | AuditAction::FollowerStorageTargetUpdate
                | AuditAction::FollowerStorageTargetDelete
                | AuditAction::MailSend
                | AuditAction::MailDeliveryFailed
                | AuditAction::AdminCreateInvitation
                | AuditAction::AdminRevokeInvitation
                | AuditAction::TagCreate
                | AuditAction::TagUpdate
                | AuditAction::TagDelete
                | AuditAction::TagAttach
                | AuditAction::TagDetach
                | AuditAction::RemoteNodeConnected
                | AuditAction::RemoteNodeGracefulDisconnect
                | AuditAction::RemoteNodeUnexpectedDisconnect
                | AuditAction::RemoteNodeHeartbeatTimeout
                | AuditAction::AdminCreateStoragePolicyForcedPurgeTask
                | AuditAction::FolderIconChange
                | AuditAction::AdminWorkspaceInspect
                | AuditAction::AdminFileDownload
                | AuditAction::AdminRevisionDownload
                | AuditAction::UserReverify
                | AuditAction::UserPasskeyCounterRegression => "share_deleted",
            };
            Some(message(code, params))
        }
        AuditAction::ShareUpdate => {
            copy_param(details, &mut params, "has_password");
            copy_param(details, &mut params, "expires_at");
            copy_param(details, &mut params, "max_downloads");
            Some(message("share_updated", params))
        }
        AuditAction::PropertySet | AuditAction::PropertyDelete => {
            copy_param(details, &mut params, "entity_type");
            copy_param(details, &mut params, "namespace");
            copy_param(details, &mut params, "name");
            Some(message("property_changed", params))
        }
        AuditAction::TagCreate | AuditAction::TagDelete => {
            copy_params(details, &mut params, &["name", "color", "team_id"]);
            Some(message("tag_snapshot", params))
        }
        AuditAction::TagUpdate => {
            copy_params(
                details,
                &mut params,
                &[
                    "name",
                    "color",
                    "previous_name",
                    "next_name",
                    "previous_color",
                    "next_color",
                    "team_id",
                ],
            );
            Some(message("tag_updated", params))
        }
        AuditAction::TagAttach | AuditAction::TagDetach => {
            copy_params(
                details,
                &mut params,
                &[
                    "operation",
                    "tag_id",
                    "tag_name",
                    "tag_color",
                    "entity_type",
                    "entity_id",
                    "file_count",
                    "folder_count",
                    "tag_count",
                    "team_id",
                ],
            );
            let code = match details.get("operation").and_then(Value::as_str) {
                Some("attach") | Some("detach") => "tag_assignment_changed",
                Some("replace") => "tag_assignment_replaced",
                Some("batch_attach") | Some("batch_detach") => "tag_assignment_batch_changed",
                _ => "tag_assignment_changed",
            };
            Some(message(code, params))
        }
        AuditAction::TrashPurgeAll => {
            copy_params(details, &mut params, &["phase", "purged", "team_id"]);
            let code = match details.get("phase").and_then(Value::as_str) {
                Some("requested") => "trash_purge_requested",
                _ => "trash_purge_finished",
            };
            Some(message(code, params))
        }
        AuditAction::ArchiveCompress
        | AuditAction::ArchiveExtract
        | AuditAction::ArchiveDownload => {
            copy_param(details, &mut params, "archive_name");
            copy_param(details, &mut params, "target_folder_id");
            Some(message("archive_selection_created", params))
        }
        AuditAction::OfflineDownload => {
            copy_param(details, &mut params, "source");
            copy_param(details, &mut params, "target_folder_id");
            Some(message("offline_download_created", params))
        }
        AuditAction::RemoteEnrollmentRedeem | AuditAction::RemoteEnrollmentAck => {
            copy_params(
                details,
                &mut params,
                &["phase", "remote_node_id", "remote_node_name", "is_enabled"],
            );
            Some(message("remote_enrollment_changed", params))
        }
        AuditAction::RemoteNodeConnected
        | AuditAction::RemoteNodeGracefulDisconnect
        | AuditAction::RemoteNodeUnexpectedDisconnect
        | AuditAction::RemoteNodeHeartbeatTimeout => {
            copy_params(
                details,
                &mut params,
                &[
                    "remote_node_id",
                    "binding_id",
                    "transport",
                    "reason",
                    "generation",
                    "outage_generation",
                    "active_lanes",
                    "lane_count",
                    "observed_at",
                    "first_lane_id",
                ],
            );
            Some(message("remote_node_connection_lifecycle", params))
        }
        AuditAction::AdminCreateInvitation | AuditAction::AdminRevokeInvitation => {
            copy_params(
                details,
                &mut params,
                &[
                    "email",
                    "status",
                    "invited_by",
                    "accepted_user_id",
                    "expires_at",
                    "mail_queued",
                ],
            );
            Some(message("invitation_snapshot", params))
        }
        AuditAction::FollowerBindingSync => {
            copy_params(details, &mut params, &["binding_id", "name", "is_enabled"]);
            Some(message("follower_binding_synced", params))
        }
        AuditAction::FollowerObjectRead
        | AuditAction::FollowerObjectWrite
        | AuditAction::FollowerObjectDelete
        | AuditAction::FollowerObjectCompose => {
            copy_params(
                details,
                &mut params,
                &[
                    "binding_id",
                    "object_key",
                    "storage_path",
                    "size",
                    "bytes_written",
                    "partial",
                    "parts",
                ],
            );
            Some(message("follower_object_changed", params))
        }
        AuditAction::FollowerStorageTargetCreate
        | AuditAction::FollowerStorageTargetUpdate
        | AuditAction::FollowerStorageTargetDelete => {
            copy_params(
                details,
                &mut params,
                &["binding_id", "target_key", "driver_type"],
            );
            Some(message("follower_storage_target_changed", params))
        }
        AuditAction::AdminRevokeUserSessions
        | AuditAction::AdminResetUserPassword
        | AuditAction::AdminDeleteConfig
        | AuditAction::FileWopiOpen
        | AuditAction::SystemSetup
        | AuditAction::ServerStart
        | AuditAction::ServerShutdown
        | AuditAction::UserChangePassword
        | AuditAction::UserConfirmPasswordReset
        | AuditAction::UserConfirmEmailChange
        | AuditAction::UserConfirmRegistration
        | AuditAction::UserLogout
        | AuditAction::UserRefreshTokenReuseDetected
        | AuditAction::UserRequestEmailChange
        | AuditAction::UserRequestPasswordReset
        | AuditAction::UserRegister
        | AuditAction::UserResendEmailChange
        | AuditAction::UserResendRegistration
        | AuditAction::UserAddressTakenNoticed => None,
    }
}

fn message(code: &str, params: BTreeMap<String, Value>) -> AuditPresentationMessage {
    AuditPresentationMessage {
        code: code.to_string(),
        params,
    }
}

fn copy_string_param(source: Option<&Value>, params: &mut BTreeMap<String, Value>, key: &str) {
    let Some(value) = source
        .and_then(|source| source.get(key))
        .and_then(Value::as_str)
    else {
        return;
    };
    params.insert(key.to_string(), Value::String(value.to_string()));
}

fn copy_param(source: &Value, params: &mut BTreeMap<String, Value>, key: &str) {
    let Some(value) = source.get(key) else {
        return;
    };
    if value.is_null() {
        return;
    }
    params.insert(key.to_string(), value.clone());
}

fn copy_params(source: &Value, params: &mut BTreeMap<String, Value>, keys: &[&str]) {
    for key in keys {
        copy_param(source, params, key);
    }
}

fn copy_param_with_legacy_key(
    source: &Value,
    params: &mut BTreeMap<String, Value>,
    key: &str,
    legacy_key: &str,
) {
    let Some(value) = source.get(key).or_else(|| source.get(legacy_key)) else {
        return;
    };
    if value.is_null() {
        return;
    }
    params.insert(key.to_string(), value.clone());
}

fn array_len_value(source: &Value, key: &str) -> Option<Value> {
    let len = source.get(key)?.as_array()?.len();
    Some(Value::Number(u64::try_from(len).ok()?.into()))
}

#[cfg(test)]
mod tests;
