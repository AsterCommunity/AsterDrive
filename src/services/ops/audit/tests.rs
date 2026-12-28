#![expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::AuditAction;
use super::context::{AuditContext, bounded_audit_value};

#[test]
fn storage_policy_promotion_details_keep_connector_transition_evidence() {
    let details = super::details(super::StoragePolicyPromotionAuditDetails {
        promotion_id: "promote_from_s3",
        source_connector_id: "asterdrive.storage.s3",
        target_connector_id: "asterdrive.storage.alibaba_oss",
        verified_blob_count: 10,
    })
    .expect("promotion audit details should serialize");

    assert_eq!(details["promotion_id"], "promote_from_s3");
    assert_eq!(details["source_connector_id"], "asterdrive.storage.s3");
    assert_eq!(
        details["target_connector_id"],
        "asterdrive.storage.alibaba_oss"
    );
    assert_eq!(details["verified_blob_count"], 10);
}

#[test]
fn bounded_audit_value_truncates_without_splitting_utf8() {
    assert_eq!(bounded_audit_value("abcdef", 3), "abc");
    assert_eq!(bounded_audit_value("猫猫猫", 4), "猫");
}

/// Verify audit action strings match existing contract.
#[test]
fn audit_action_strings_match_existing_contract() {
    let cases = [
        (AuditAction::AdminCreateUser, "admin_create_user"),
        (AuditAction::AdminForceDeleteUser, "admin_force_delete_user"),
        (AuditAction::AdminCreateTeam, "admin_create_team"),
        (AuditAction::AdminCreatePolicy, "admin_create_policy"),
        (AuditAction::AdminUpdatePolicy, "admin_update_policy"),
        (AuditAction::AdminDeletePolicy, "admin_delete_policy"),
        (
            AuditAction::AdminTriggerStorageAction,
            "admin_trigger_storage_action",
        ),
        (
            AuditAction::AdminCreatePolicyGroup,
            "admin_create_policy_group",
        ),
        (AuditAction::AdminArchiveTeam, "admin_archive_team"),
        (AuditAction::AdminRestoreTeam, "admin_restore_team"),
        (
            AuditAction::AdminDeletePolicyGroup,
            "admin_delete_policy_group",
        ),
        (
            AuditAction::AdminMigratePolicyGroupUsers,
            "admin_migrate_policy_group_users",
        ),
        (
            AuditAction::AdminRevokeUserSessions,
            "admin_revoke_user_sessions",
        ),
        (
            AuditAction::AdminResetUserPassword,
            "admin_reset_user_password",
        ),
        (AuditAction::AdminUpdateTeam, "admin_update_team"),
        (
            AuditAction::AdminUpdatePolicyGroup,
            "admin_update_policy_group",
        ),
        (AuditAction::AdminUpdateUser, "admin_update_user"),
        (AuditAction::AdminDeleteConfig, "admin_delete_config"),
        (AuditAction::AdminDeleteShare, "admin_delete_share"),
        (AuditAction::AdminForceUnlock, "admin_force_unlock"),
        (
            AuditAction::AdminCleanupExpiredLocks,
            "admin_cleanup_expired_locks",
        ),
        (AuditAction::AdminCleanupTasks, "admin_cleanup_tasks"),
        (
            AuditAction::AdminCreateBlobMaintenanceTask,
            "admin_create_blob_maintenance_task",
        ),
        (
            AuditAction::AdminCreateRemoteNode,
            "admin_create_remote_node",
        ),
        (
            AuditAction::AdminUpdateRemoteNode,
            "admin_update_remote_node",
        ),
        (
            AuditAction::AdminDeleteRemoteNode,
            "admin_delete_remote_node",
        ),
        (AuditAction::AdminTestRemoteNode, "admin_test_remote_node"),
        (
            AuditAction::AdminCreateRemoteNodeEnrollmentToken,
            "admin_create_remote_node_enrollment_token",
        ),
        (
            AuditAction::AdminCreateRemoteStorageTarget,
            "admin_create_remote_storage_target",
        ),
        (
            AuditAction::AdminUpdateRemoteStorageTarget,
            "admin_update_remote_storage_target",
        ),
        (
            AuditAction::AdminDeleteRemoteStorageTarget,
            "admin_delete_remote_storage_target",
        ),
        (
            AuditAction::AdminCreateExternalAuthProvider,
            "admin_create_external_auth_provider",
        ),
        (
            AuditAction::AdminUpdateExternalAuthProvider,
            "admin_update_external_auth_provider",
        ),
        (
            AuditAction::AdminDeleteExternalAuthProvider,
            "admin_delete_external_auth_provider",
        ),
        (
            AuditAction::AdminTestExternalAuthProvider,
            "admin_test_external_auth_provider",
        ),
        (AuditAction::BatchCopy, "batch_copy"),
        (AuditAction::BatchDelete, "batch_delete"),
        (AuditAction::BatchMove, "batch_move"),
        (AuditAction::ConfigActionExecute, "config_action_execute"),
        (AuditAction::ConfigUpdate, "config_update"),
        (AuditAction::FileCopy, "file_copy"),
        (AuditAction::FileCreate, "file_create"),
        (AuditAction::FileDelete, "file_delete"),
        (AuditAction::FileDownload, "file_download"),
        (AuditAction::FileDirectLinkCreate, "file_direct_link_create"),
        (AuditAction::FileEdit, "file_edit"),
        (AuditAction::FileMove, "file_move"),
        (AuditAction::FileRename, "file_rename"),
        (AuditAction::FileUpload, "file_upload"),
        (
            AuditAction::FilePreviewLinkCreate,
            "file_preview_link_create",
        ),
        (AuditAction::FileWopiOpen, "file_wopi_open"),
        (AuditAction::FileUploadCancel, "file_upload_cancel"),
        (AuditAction::FileRestore, "file_restore"),
        (AuditAction::FilePurge, "file_purge"),
        (AuditAction::FileLock, "file_lock"),
        (AuditAction::FileUnlock, "file_unlock"),
        (AuditAction::FileVersionRestore, "file_version_restore"),
        (AuditAction::FileVersionDelete, "file_version_delete"),
        (AuditAction::FolderCopy, "folder_copy"),
        (AuditAction::FolderCreate, "folder_create"),
        (AuditAction::FolderDelete, "folder_delete"),
        (AuditAction::FolderMove, "folder_move"),
        (AuditAction::FolderPolicyChange, "folder_policy_change"),
        (AuditAction::FolderRename, "folder_rename"),
        (AuditAction::FolderRestore, "folder_restore"),
        (AuditAction::FolderPurge, "folder_purge"),
        (AuditAction::FolderLock, "folder_lock"),
        (AuditAction::FolderUnlock, "folder_unlock"),
        (AuditAction::FolderIconChange, "folder_icon_change"),
        (AuditAction::PropertySet, "property_set"),
        (AuditAction::PropertyDelete, "property_delete"),
        (AuditAction::ShareBatchDelete, "share_batch_delete"),
        (AuditAction::ShareCreate, "share_create"),
        (AuditAction::ShareDelete, "share_delete"),
        (AuditAction::ShareUpdate, "share_update"),
        (AuditAction::SystemSetup, "system_setup"),
        (AuditAction::ServerStart, "server_start"),
        (AuditAction::ServerShutdown, "server_shutdown"),
        (AuditAction::TeamArchive, "team_archive"),
        (AuditAction::TeamCleanupExpired, "team_cleanup_expired"),
        (AuditAction::TeamCreate, "team_create"),
        (AuditAction::TeamMemberAdd, "team_member_add"),
        (AuditAction::TeamMemberRemove, "team_member_remove"),
        (AuditAction::TeamMemberUpdate, "team_member_update"),
        (AuditAction::TeamRestore, "team_restore"),
        (AuditAction::TeamUpdate, "team_update"),
        (AuditAction::TaskRetry, "task_retry"),
        (AuditAction::ArchiveCompress, "archive_compress"),
        (AuditAction::ArchiveExtract, "archive_extract"),
        (AuditAction::ArchiveDownload, "archive_download"),
        (AuditAction::OfflineDownload, "offline_download"),
        (AuditAction::TrashPurgeAll, "trash_purge_all"),
        (
            AuditAction::RemoteEnrollmentRedeem,
            "remote_enrollment_redeem",
        ),
        (AuditAction::RemoteEnrollmentAck, "remote_enrollment_ack"),
        (AuditAction::RemoteNodeConnected, "remote_node_connected"),
        (
            AuditAction::RemoteNodeGracefulDisconnect,
            "remote_node_graceful_disconnect",
        ),
        (
            AuditAction::RemoteNodeUnexpectedDisconnect,
            "remote_node_unexpected_disconnect",
        ),
        (
            AuditAction::RemoteNodeHeartbeatTimeout,
            "remote_node_heartbeat_timeout",
        ),
        (
            AuditAction::UserRevokeOtherSessions,
            "user_revoke_other_sessions",
        ),
        (AuditAction::UserRevokeSession, "user_revoke_session"),
        (
            AuditAction::UserUpdatePreferences,
            "user_update_preferences",
        ),
        (AuditAction::UserUpdateProfile, "user_update_profile"),
        (AuditAction::UserUploadAvatar, "user_upload_avatar"),
        (AuditAction::UserSetAvatarSource, "user_set_avatar_source"),
        (AuditAction::UserUpdateWopiInfo, "user_update_wopi_info"),
        (AuditAction::WebdavAccountCreate, "webdav_account_create"),
        (AuditAction::WebdavAccountDelete, "webdav_account_delete"),
        (AuditAction::WebdavAccountToggle, "webdav_account_toggle"),
        (
            AuditAction::WebdavAccountAccessModeUpdate,
            "webdav_account_access_mode_update",
        ),
        (AuditAction::WebdavAccountUpdate, "webdav_account_update"),
        (
            AuditAction::TeamWebdavAccountCreate,
            "team_webdav_account_create",
        ),
        (
            AuditAction::TeamWebdavAccountDelete,
            "team_webdav_account_delete",
        ),
        (
            AuditAction::TeamWebdavAccountToggle,
            "team_webdav_account_toggle",
        ),
        (
            AuditAction::TeamWebdavAccountAccessModeUpdate,
            "team_webdav_account_access_mode_update",
        ),
        (
            AuditAction::TeamWebdavAccountUpdate,
            "team_webdav_account_update",
        ),
        (AuditAction::UserChangePassword, "user_change_password"),
        (
            AuditAction::UserConfirmPasswordReset,
            "user_confirm_password_reset",
        ),
        (
            AuditAction::UserConfirmEmailChange,
            "user_confirm_email_change",
        ),
        (
            AuditAction::UserConfirmRegistration,
            "user_confirm_registration",
        ),
        (AuditAction::UserLogin, "user_login"),
        (AuditAction::UserLogout, "user_logout"),
        (
            AuditAction::UserExternalAuthLogin,
            "user_external_auth_login",
        ),
        (AuditAction::UserExternalAuthLink, "user_external_auth_link"),
        (
            AuditAction::UserExternalAuthUnlink,
            "user_external_auth_unlink",
        ),
        (
            AuditAction::UserRefreshTokenReuseDetected,
            "user_refresh_token_reuse_detected",
        ),
        (
            AuditAction::UserRequestEmailChange,
            "user_request_email_change",
        ),
        (
            AuditAction::UserRequestPasswordReset,
            "user_request_password_reset",
        ),
        (AuditAction::UserRegister, "user_register"),
        (
            AuditAction::UserResendEmailChange,
            "user_resend_email_change",
        ),
        (
            AuditAction::UserResendRegistration,
            "user_resend_registration",
        ),
        (
            AuditAction::UserAddressTakenNoticed,
            "user_address_taken_noticed",
        ),
        (AuditAction::FollowerBindingSync, "follower_binding_sync"),
        (AuditAction::FollowerObjectRead, "follower_object_read"),
        (AuditAction::FollowerObjectWrite, "follower_object_write"),
        (AuditAction::FollowerObjectDelete, "follower_object_delete"),
        (
            AuditAction::FollowerObjectCompose,
            "follower_object_compose",
        ),
        (
            AuditAction::FollowerStorageTargetCreate,
            "follower_storage_target_create",
        ),
        (
            AuditAction::FollowerStorageTargetUpdate,
            "follower_storage_target_update",
        ),
        (
            AuditAction::FollowerStorageTargetDelete,
            "follower_storage_target_delete",
        ),
        (AuditAction::MailSend, "mail_send"),
        (AuditAction::MailDeliveryFailed, "mail_delivery_failed"),
    ];

    for (action, expected) in cases {
        assert_eq!(action.as_str(), expected);
        assert_eq!(action.as_ref(), expected);
        assert_eq!(action.to_string(), expected);
        assert_eq!(AuditAction::from_str_name(expected), Some(action));
    }
}

use crate::runtime::SharedRuntimeState;
use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{
    AuditLogEntry as ForgeAuditLogEntry, AuditLogFilter, AuditLogOrder, AuditLogQuery,
    AuditLogSortKey, PAGE_LIMIT_MAX,
};

async fn entries_for_action<S: SharedRuntimeState>(
    state: &S,
    action: AuditAction,
) -> Vec<ForgeAuditLogEntry> {
    let action_name = action.as_str();
    let mut cursor = None;
    let mut items = Vec::new();
    loop {
        let page = state
            .audit_store()
            .find_with_filters_cursor(AuditLogQuery {
                filter: AuditLogFilter {
                    action: Some(action_name),
                    ..AuditLogFilter::default()
                },
                order: AuditLogOrder {
                    key: AuditLogSortKey::CreatedAt,
                    direction: SortOrder::Asc,
                },
                limit: PageLimit::new(PAGE_LIMIT_MAX, PAGE_LIMIT_MAX),
                cursor: cursor.as_ref(),
            })
            .await
            .expect("audit query should succeed");
        items.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    items
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn log_uses_owned_writer_and_flush_keeps_admission_open() {
    let state = crate::runtime::tasks::test_support::setup_primary_state().await;
    let state = state.get_ref();

    // A permanently invalid record (negative actor id) must be rejected before queue
    // admission so unrelated accepted records and flush remain usable.
    super::log(
        state,
        &AuditContext {
            user_id: -1,
            ip_address: None,
            user_agent: None,
        },
        AuditAction::FileDownload,
        crate::services::ops::audit::AuditEntityType::File,
        Some(6),
        Some("invalid.txt"),
        None,
    )
    .await;

    super::log(
        state,
        &AuditContext {
            user_id: 42,
            ip_address: None,
            user_agent: None,
        },
        AuditAction::FileDownload,
        crate::services::ops::audit::AuditEntityType::File,
        Some(7),
        Some("report.txt"),
        None,
    )
    .await;

    super::flush(state).await.unwrap();
    let entries = entries_for_action(state, AuditAction::FileDownload).await;
    assert_eq!(entries.len(), 1);

    super::log_with_details(
        state,
        &AuditContext::system(),
        AuditAction::RemoteNodeConnected,
        crate::services::ops::audit::AuditEntityType::RemoteNode,
        Some(42),
        Some("edge-a"),
        || {
            super::details(super::RemoteNodeConnectionAuditDetails {
                remote_node_id: 42,
                binding_id: 42,
                transport: "reverse_tunnel",
                reason: "connected",
                generation: 1,
                outage_generation: 0,
                active_lanes: 1,
                lane_count: 1,
                observed_at: chrono::Utc::now(),
                first_lane_id: Some("lane-0"),
            })
        },
    )
    .await;

    super::flush(state).await.unwrap();
    let entries = entries_for_action(state, AuditAction::RemoteNodeConnected).await;
    let entry = entries.first().expect("remote node audit row should exist");
    assert_eq!(entry.user_id, 0);
    assert_eq!(entry.entity_id, Some(42));
    let details = entry
        .details
        .as_deref()
        .expect("remote node details should exist");
    assert!(details.contains("\"transport\":\"reverse_tunnel\""));
    assert!(!details.contains("access-key"));
    assert!(!details.contains("secret-key"));
}

#[tokio::test]
async fn follower_state_can_record_allowed_audit_log() {
    let state = crate::runtime::tasks::test_support::setup_primary_state().await;
    let follower = state.get_ref().follower_view();

    super::log(
        &follower,
        &AuditContext::system(),
        AuditAction::FollowerObjectWrite,
        crate::services::ops::audit::AuditEntityType::File,
        None,
        Some("remote/object.bin"),
        None,
    )
    .await;

    super::flush(&follower).await.unwrap();
    let entries = entries_for_action(&follower, AuditAction::FollowerObjectWrite).await;
    assert_eq!(entries.len(), 1);
}

#[tokio::test]
async fn log_with_details_skips_details_when_action_scope_excludes_action() {
    let state = crate::runtime::tasks::test_support::setup_primary_state().await;
    let state = state.get_ref();
    let calls = AtomicUsize::new(0);

    // FileUpload is a workspace mutation, always outside the configurable best-effort scope.
    super::log_with_details(
        state,
        &AuditContext {
            user_id: 42,
            ip_address: None,
            user_agent: None,
        },
        AuditAction::FileUpload,
        crate::services::ops::audit::AuditEntityType::File,
        Some(7),
        Some("report.txt"),
        || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(serde_json::json!({"should": "not happen"}))
        },
    )
    .await;

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    super::flush(state).await.unwrap();
    assert!(
        entries_for_action(state, AuditAction::FileUpload)
            .await
            .is_empty()
    );
}
