use super::*;

#[test]
fn presentation_includes_config_key_and_value_detail() {
    let presentation = build_audit_presentation(
        AuditAction::ConfigUpdate,
        AuditEntityType::SystemConfig,
        Some(42),
        Some("audit_log_recorded_actions"),
        Some(r#"{"value":"[\"user_login\"]"}"#),
    )
    .expect("presentation should be built");

    assert_eq!(presentation.summary.as_ref().unwrap().code, "config_update");
    assert_eq!(
        presentation.summary.as_ref().unwrap().params.get("key"),
        Some(&Value::String("audit_log_recorded_actions".to_string()))
    );
    assert_eq!(
        presentation.detail.as_ref().unwrap().code,
        "config_value_updated"
    );
}

#[test]
fn presentation_handles_malformed_details_with_safe_fallback_fields() {
    let presentation = build_audit_presentation(
        AuditAction::FileDownload,
        AuditEntityType::File,
        Some(7),
        Some("report.txt"),
        Some("not json"),
    )
    .expect("presentation should be built");

    assert_eq!(presentation.summary.as_ref().unwrap().code, "file_download");
    assert!(presentation.detail.is_none());
    assert_eq!(presentation.target.as_ref().unwrap().code, "file");
}

#[test]
fn presentation_includes_folder_policy_change_detail() {
    let presentation = build_audit_presentation(
        AuditAction::FolderPolicyChange,
        AuditEntityType::Folder,
        Some(7),
        Some("Projects"),
        Some(r#"{"previous_policy_id":2,"policy_id":5}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "folder_policy_changed");
    assert_eq!(detail.params.get("previous_policy_id"), Some(&2.into()));
    assert_eq!(detail.params.get("policy_id"), Some(&5.into()));
}

#[test]
fn forced_policy_purge_audit_exposes_digest_but_not_free_text_reason() {
    let presentation = build_audit_presentation(
        AuditAction::AdminCreateStoragePolicyForcedPurgeTask,
        AuditEntityType::StoragePolicy,
        Some(7),
        Some("Lost storage"),
        Some(r#"{"task_id":42,"impact_digest":"impact-hash","reason":"Bearer secret"}"#),
    )
    .expect("forced purge audit presentation should exist");

    let detail = presentation
        .detail
        .expect("forced purge detail should exist");
    assert_eq!(detail.code, "storage_policy_forced_purge_task_created");
    assert_eq!(detail.params.get("task_id"), Some(&42.into()));
    assert_eq!(
        detail.params.get("impact_digest"),
        Some(&Value::String("impact-hash".to_string()))
    );
    assert!(!detail.params.contains_key("reason"));
}

#[test]
fn presentation_includes_file_location_detail() {
    let presentation = build_audit_presentation(
        AuditAction::FileDelete,
        AuditEntityType::File,
        Some(7),
        Some("report.txt"),
        Some(r#"{"folder_id":3,"path":"/Projects/report.txt"}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "file_location");
    assert_eq!(
        detail.params.get("path"),
        Some(&Value::String("/Projects/report.txt".to_string()))
    );
    assert_eq!(detail.params.get("folder_id"), Some(&3.into()));
}

#[test]
fn presentation_includes_file_transfer_detail() {
    let presentation = build_audit_presentation(
        AuditAction::FileMove,
        AuditEntityType::File,
        Some(7),
        Some("report.txt"),
        Some(
            r#"{"source_folder_id":2,"source_path":"/Inbox/report.txt","target_folder_id":3,"target_path":"/Projects/report.txt","previous_name":"report.txt","next_name":"report.txt"}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "file_transfer");
    assert_eq!(
        detail.params.get("source_path"),
        Some(&Value::String("/Inbox/report.txt".to_string()))
    );
    assert_eq!(
        detail.params.get("target_path"),
        Some(&Value::String("/Projects/report.txt".to_string()))
    );
}

#[test]
fn presentation_includes_admin_user_snapshot_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminCreateUser,
        AuditEntityType::User,
        Some(7),
        Some("alice"),
        Some(
            r#"{"email":"alice@example.com","email_verified":true,"role":"admin","status":"active","must_change_password":false,"temporary_password_generated":true,"storage_quota":1073741824,"policy_group_id":3}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "admin_user_created_snapshot");
    assert_eq!(
        detail.params.get("email"),
        Some(&Value::String("alice@example.com".to_string()))
    );
    assert_eq!(detail.params.get("policy_group_id"), Some(&3.into()));
}

#[test]
fn presentation_includes_admin_user_update_diff_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminUpdateUser,
        AuditEntityType::User,
        Some(7),
        Some("alice"),
        Some(
            r#"{"changed_fields":["role","storage_quota"],"previous_role":"user","role":"admin","previous_status":"active","status":"active","previous_email_verified":false,"email_verified":false,"previous_must_change_password":false,"must_change_password":false,"previous_storage_quota":1024,"storage_quota":2048}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "admin_user_updated_diff");
    assert_eq!(
        detail.params.get("previous_role"),
        Some(&Value::String("user".to_string()))
    );
    assert_eq!(
        detail.params.get("role"),
        Some(&Value::String("admin".to_string()))
    );
}

#[test]
fn presentation_includes_storage_policy_connector_id() {
    let presentation = build_audit_presentation(
        AuditAction::AdminTriggerStorageAction,
        AuditEntityType::StoragePolicy,
        Some(7),
        Some("OneDrive"),
        Some(
            r#"{"action":"storage_credential_oauth","connector_id":"asterdrive.storage.onedrive","used_draft_values":false,"mutates_remote_state":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "storage_policy_action_triggered");
    assert_eq!(
        detail.params.get("connector_id"),
        Some(&Value::String("asterdrive.storage.onedrive".to_string()))
    );
    assert!(!detail.params.contains_key("driver_type"));
}

#[test]
fn presentation_maps_legacy_storage_policy_driver_type_to_connector_id() {
    let presentation = build_audit_presentation(
        AuditAction::AdminCreatePolicy,
        AuditEntityType::StoragePolicy,
        Some(7),
        Some("S3"),
        Some(
            r#"{"driver_type":"s3","remote_node_id":null,"max_file_size":1048576,"chunk_size":5242880,"is_default":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "storage_policy_snapshot");
    assert_eq!(
        detail.params.get("connector_id"),
        Some(&Value::String("s3".to_string()))
    );
    assert!(!detail.params.contains_key("driver_type"));
}

#[test]
fn presentation_includes_policy_group_migration_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminMigratePolicyGroupUsers,
        AuditEntityType::PolicyGroup,
        Some(1),
        Some("Default"),
        Some(
            r#"{"source_group_id":1,"source_group_name":"Default","target_group_id":2,"target_group_name":"Archive","affected_users":4,"affected_teams":2,"migrated_assignments":6}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "policy_group_migration_finished");
    assert_eq!(
        detail.params.get("target_group_name"),
        Some(&Value::String("Archive".to_string()))
    );
    assert_eq!(detail.params.get("migrated_assignments"), Some(&6.into()));
}

#[test]
fn presentation_includes_external_auth_login_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserExternalAuthLogin,
        AuditEntityType::ExternalAuthIdentity,
        Some(9),
        Some("oidc"),
        Some(
            r#"{"provider_key":"oidc","issuer":"https://idp.example.com","subject":"sub-1","linked":true,"auto_provisioned":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "external_auth_login_completed");
    assert_eq!(
        detail.params.get("provider_key"),
        Some(&Value::String("oidc".to_string()))
    );
    assert_eq!(detail.params.get("linked"), Some(&Value::Bool(true)));
}

#[test]
fn presentation_includes_external_auth_link_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserExternalAuthLink,
        AuditEntityType::ExternalAuthIdentity,
        None,
        Some("oidc"),
        Some(
            r#"{"provider_key":"oidc","issuer":"https://idp.example.com","subject":"sub-1","linked":true,"auto_provisioned":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "external_auth_linked");
    assert_eq!(
        detail.params.get("subject"),
        Some(&Value::String("sub-1".to_string()))
    );
}

#[test]
fn presentation_includes_preferences_update_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserUpdatePreferences,
        AuditEntityType::User,
        Some(9),
        Some("alice"),
        Some(
            r#"{"changed_fields":["theme_mode","language"],"custom_upsert_count":2,"custom_remove_count":1}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "user_preferences_updated");
    assert_eq!(detail.params.get("custom_upsert_count"), Some(&2.into()));
    assert_eq!(detail.params.get("custom_remove_count"), Some(&1.into()));
}

#[test]
fn presentation_includes_avatar_upload_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserUploadAvatar,
        AuditEntityType::User,
        Some(9),
        Some("alice"),
        Some(r#"{"source":"upload","version":3}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "user_avatar_uploaded");
    assert_eq!(
        detail.params.get("source"),
        Some(&Value::String("upload".to_string()))
    );
    assert_eq!(detail.params.get("version"), Some(&3.into()));
}

#[test]
fn presentation_includes_remote_node_param_test_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminTestRemoteNode,
        AuditEntityType::RemoteNode,
        None,
        Some("https://follower.example.com"),
        Some(
            r#"{"base_url":"https://follower.example.com","success":true,"protocol_version":"1.0","supports_list":true,"supports_range_read":true,"supports_stream_upload":true,"supports_capacity":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "remote_node_connection_tested");
    assert_eq!(
        detail.params.get("protocol_version"),
        Some(&Value::String("1.0".to_string()))
    );
}

#[test]
fn presentation_includes_webdav_account_detail() {
    let presentation = build_audit_presentation(
        AuditAction::TeamWebdavAccountCreate,
        AuditEntityType::WebdavAccount,
        Some(9),
        Some("dav-ci"),
        Some(r#"{"username":"dav-ci","team_id":4,"root_folder_id":8,"is_active":true}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "team_webdav_account_changed");
    assert_eq!(
        detail.params.get("username"),
        Some(&Value::String("dav-ci".to_string()))
    );
    assert_eq!(detail.params.get("team_id"), Some(&4.into()));
    assert_eq!(detail.params.get("root_folder_id"), Some(&8.into()));
}

#[test]
fn presentation_includes_webdav_account_update_detail() {
    let presentation = build_audit_presentation(
        AuditAction::WebdavAccountUpdate,
        AuditEntityType::WebdavAccount,
        Some(9),
        Some("dav-edit"),
        Some(
            r#"{"old_root_folder_id":8,"old_root_folder_path":"/Photos","new_root_folder_id":12,"new_root_folder_path":"/Work","old_access_mode":"read_only","new_access_mode":"read_write","old_is_active":true,"new_is_active":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "webdav_account_updated");
    assert_eq!(detail.params.get("old_root_folder_id"), Some(&8.into()));
    assert_eq!(
        detail.params.get("old_root_folder_path"),
        Some(&Value::String("/Photos".to_string()))
    );
    assert_eq!(detail.params.get("new_root_folder_id"), Some(&12.into()));
    assert_eq!(
        detail.params.get("new_root_folder_path"),
        Some(&Value::String("/Work".to_string()))
    );
    assert_eq!(
        detail.params.get("old_access_mode"),
        Some(&Value::String("read_only".to_string()))
    );
    assert_eq!(
        detail.params.get("new_access_mode"),
        Some(&Value::String("read_write".to_string()))
    );
    assert_eq!(detail.params.get("old_is_active"), Some(&true.into()));
    assert_eq!(detail.params.get("new_is_active"), Some(&false.into()));
    assert!(!detail.params.contains_key("team_id"));
}

#[test]
fn presentation_includes_team_webdav_account_update_detail() {
    let presentation = build_audit_presentation(
        AuditAction::TeamWebdavAccountUpdate,
        AuditEntityType::WebdavAccount,
        Some(9),
        Some("dav-team-edit"),
        Some(
            r#"{"team_id":4,"old_root_folder_id":8,"old_root_folder_path":"/TeamA","new_root_folder_id":null,"new_root_folder_path":null,"old_access_mode":"read_write","new_access_mode":"read_only","old_is_active":true,"new_is_active":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "team_webdav_account_updated");
    assert_eq!(detail.params.get("team_id"), Some(&4.into()));
    assert_eq!(
        detail.params.get("old_root_folder_path"),
        Some(&Value::String("/TeamA".to_string()))
    );
    assert!(!detail.params.contains_key("new_root_folder_path"));
    assert_eq!(
        detail.params.get("old_access_mode"),
        Some(&Value::String("read_write".to_string()))
    );
    assert_eq!(
        detail.params.get("new_access_mode"),
        Some(&Value::String("read_only".to_string()))
    );
    assert_eq!(detail.params.get("old_is_active"), Some(&true.into()));
    assert_eq!(detail.params.get("new_is_active"), Some(&false.into()));
}

#[test]
fn presentation_includes_passkey_login_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserPasskeyLogin,
        AuditEntityType::Passkey,
        Some(9),
        Some("MacBook Touch ID"),
        Some(r#"{"passkey_id":9,"name":"MacBook Touch ID","password_change_required":false}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "passkey_login_completed");
    assert_eq!(detail.params.get("passkey_id"), Some(&9.into()));
    assert_eq!(
        detail.params.get("name"),
        Some(&Value::String("MacBook Touch ID".to_string()))
    );
}

#[test]
fn presentation_distinguishes_mfa_pending_login_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserLogin,
        AuditEntityType::AuthSession,
        None,
        Some("alice"),
        Some(r#"{"mfa_required":true,"available_methods":["totp","recovery_code"]}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "user_login_mfa_required");
    assert_eq!(detail.params.get("mfa_required"), Some(&Value::Bool(true)));
}

#[test]
fn presentation_includes_mfa_failure_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserMfaChallengeFailed,
        AuditEntityType::MfaFactor,
        Some(9),
        Some("totp"),
        Some(
            r#"{"method":"totp","flow_id":9,"attempt_count":2,"failure_reason":"auth.mfa_code_invalid"}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "mfa_challenge_failed");
    assert_eq!(
        detail.params.get("method"),
        Some(&Value::String("totp".to_string()))
    );
    assert_eq!(detail.params.get("attempt_count"), Some(&2.into()));
    assert_eq!(
        detail.params.get("failure_reason"),
        Some(&Value::String("auth.mfa_code_invalid".to_string()))
    );
}

#[test]
fn presentation_includes_mfa_management_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserMfaEnable,
        AuditEntityType::MfaFactor,
        Some(9),
        Some("Authenticator app"),
        Some(
            r#"{"method":"totp","factor_id":9,"factor_name":"Authenticator app","recovery_code_count":10}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "mfa_management_changed");
    assert_eq!(
        detail.params.get("method"),
        Some(&Value::String("totp".to_string()))
    );
    assert_eq!(detail.params.get("recovery_code_count"), Some(&10.into()));
}

#[test]
fn presentation_includes_external_auth_unlink_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserExternalAuthUnlink,
        AuditEntityType::ExternalAuthIdentity,
        Some(9),
        Some("oidc"),
        Some(r#"{"provider_key":"oidc","issuer":"https://idp.example.com","subject":"sub-1"}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "external_auth_unlinked");
    assert_eq!(
        detail.params.get("provider_key"),
        Some(&Value::String("oidc".to_string()))
    );
    assert_eq!(
        detail.params.get("subject"),
        Some(&Value::String("sub-1".to_string()))
    );
}

#[test]
fn presentation_includes_share_delete_detail() {
    let presentation = build_audit_presentation(
        AuditAction::ShareDelete,
        AuditEntityType::Share,
        Some(12),
        Some("shr_test"),
        Some(
            r#"{"token":"shr_test","target_type":"file","target_id":44,"team_id":3,"has_password":true,"max_downloads":5}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "share_deleted");
    assert_eq!(
        detail.params.get("target_type"),
        Some(&Value::String("file".to_string()))
    );
    assert_eq!(detail.params.get("target_id"), Some(&44.into()));
}

#[test]
fn presentation_includes_share_create_detail() {
    let presentation = build_audit_presentation(
        AuditAction::ShareCreate,
        AuditEntityType::Share,
        Some(12),
        Some("shr_test"),
        Some(
            r#"{"token":"shr_test","target_type":"folder","target_id":44,"has_password":false,"max_downloads":0}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "share_created");
    assert_eq!(
        detail.params.get("target_type"),
        Some(&Value::String("folder".to_string()))
    );
}

#[test]
fn presentation_includes_remote_enrollment_detail() {
    let presentation = build_audit_presentation(
        AuditAction::RemoteEnrollmentAck,
        AuditEntityType::RemoteNode,
        Some(8),
        Some("edge-1"),
        Some(
            r#"{"phase":"acked","remote_node_id":8,"remote_node_name":"edge-1","is_enabled":true}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "remote_enrollment_changed");
    assert_eq!(
        detail.params.get("phase"),
        Some(&Value::String("acked".to_string()))
    );
}

#[test]
fn presentation_includes_remote_node_connection_lifecycle_detail() {
    let presentation = build_audit_presentation(
        AuditAction::RemoteNodeHeartbeatTimeout,
        AuditEntityType::RemoteNode,
        Some(42),
        Some("edge-a"),
        Some(
            r#"{"remote_node_id":42,"binding_id":42,"transport":"reverse_tunnel","reason":"heartbeat_timeout","generation":3,"outage_generation":2,"active_lanes":0,"lane_count":4,"observed_at":"2026-08-20T10:00:00Z","first_lane_id":"lane-0"}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "remote_node_connection_lifecycle");
    assert_eq!(
        detail.params.get("reason"),
        Some(&Value::String("heartbeat_timeout".to_string()))
    );
    assert_eq!(detail.params.get("generation"), Some(&Value::from(3)));
    assert_eq!(detail.params.get("active_lanes"), Some(&Value::from(0)));
    assert_eq!(detail.params.get("lane_count"), Some(&Value::from(4)));
}

#[test]
fn audit_query_sanitizers_redact_sensitive_details_and_formula_names() {
    assert_eq!(
        sanitize_entity_name("remote_node", Some("=HYPERLINK(\"x\")".to_string())),
        Some("=HYPERLINK(\"x\")".to_string())
    );
    assert_eq!(
        sanitize_entity_name("share", Some("=share-token".to_string())),
        None
    );
    let safe = sanitize_details(Some(
        r#"{"remote_node_id":42,"access_key":"access","secret_key":"secret","nested":[{"token":"tok"}],"temporary_password_generated":true,"transport":"reverse_tunnel"}"#,
    ))
    .expect("valid details should sanitize");
    assert!(safe.contains("remote_node_id"));
    assert!(safe.contains("transport"));
    assert!(!safe.contains("access_key"));
    assert!(!safe.contains("secret_key"));
    assert!(!safe.contains("token"));
    assert!(safe.contains("temporary_password_generated"));
    assert!(sanitize_details(Some("not-json")).is_none());
}

#[test]
fn presentation_includes_invitation_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminCreateInvitation,
        AuditEntityType::Invitation,
        Some(8),
        Some("dev@example.com"),
        Some(
            r#"{"email":"dev@example.com","status":"pending","invited_by":1,"expires_at":"2026-06-14T00:00:00Z","mail_queued":true}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "invitation_snapshot");
    assert_eq!(
        detail.params.get("email"),
        Some(&Value::String("dev@example.com".to_string()))
    );
}

#[test]
fn presentation_includes_follower_object_detail() {
    let presentation = build_audit_presentation(
        AuditAction::FollowerObjectWrite,
        AuditEntityType::File,
        None,
        Some("ab/cd/object"),
        Some(
            r#"{"binding_id":2,"object_key":"ab/cd/object","storage_path":"ab/cd/object","size":128,"bytes_written":128,"partial":false}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "follower_object_changed");
    assert_eq!(detail.params.get("binding_id"), Some(&2.into()));
    assert_eq!(
        detail.params.get("object_key"),
        Some(&Value::String("ab/cd/object".to_string()))
    );
}

#[test]
fn presentation_includes_tag_update_detail() {
    let presentation = build_audit_presentation(
        AuditAction::TagUpdate,
        AuditEntityType::Tag,
        Some(5),
        Some("backend"),
        Some(
            r##"{"name":"backend","color":"#3b82f6","previous_name":"api","next_name":"backend","previous_color":"#ef4444","next_color":"#3b82f6"}"##,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "tag_updated");
    assert_eq!(
        detail.params.get("previous_name"),
        Some(&Value::String("api".to_string()))
    );
    assert_eq!(
        detail.params.get("next_color"),
        Some(&Value::String("#3b82f6".to_string()))
    );
}

#[test]
fn presentation_includes_batch_tag_assignment_detail() {
    let presentation = build_audit_presentation(
        AuditAction::TagAttach,
        AuditEntityType::Tag,
        Some(5),
        Some("backend"),
        Some(
            r#"{"operation":"batch_attach","tag_id":5,"tag_name":"backend","file_count":3,"folder_count":1}"#,
        ),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "tag_assignment_batch_changed");
    assert_eq!(detail.params.get("file_count"), Some(&3.into()));
    assert_eq!(detail.params.get("folder_count"), Some(&1.into()));
}

#[test]
fn presentation_distinguishes_requested_trash_purge_detail() {
    let presentation = build_audit_presentation(
        AuditAction::TrashPurgeAll,
        AuditEntityType::Trash,
        Some(12),
        Some("Empty trash"),
        Some(r#"{"phase":"requested","team_id":4}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "trash_purge_requested");
    assert_eq!(
        detail.params.get("phase"),
        Some(&Value::String("requested".to_string()))
    );
    assert_eq!(detail.params.get("team_id"), Some(&4.into()));
}

#[test]
fn presentation_counts_blob_ids_for_blob_maintenance_detail() {
    let presentation = build_audit_presentation(
        AuditAction::AdminCreateBlobMaintenanceTask,
        AuditEntityType::Task,
        Some(10),
        Some("blob maintenance"),
        Some(r#"{"action":"verify","blob_ids":[1,2,3]}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "blob_maintenance_task_created");
    assert_eq!(
        detail.params.get("action"),
        Some(&Value::String("verify".to_string()))
    );
    assert_eq!(detail.params.get("blob_count"), Some(&3.into()));
}

/// Verify remote storage target details use storage target translation code.
#[test]
fn remote_storage_target_details_use_storage_target_translation_code() {
    for action in [
        AuditAction::AdminCreateRemoteStorageTarget,
        AuditAction::AdminUpdateRemoteStorageTarget,
        AuditAction::AdminDeleteRemoteStorageTarget,
    ] {
        let presentation = build_audit_presentation(
            action,
            AuditEntityType::SystemConfig,
            None,
            Some("remote ingress"),
            Some(r#"{"target_key":"primary","driver_type":"s3"}"#),
        )
        .unwrap();
        let detail = presentation.detail.unwrap();
        assert_eq!(detail.code, "remote_storage_target_snapshot");
        assert_eq!(detail.params["target_key"], "primary");
        assert_eq!(detail.params["driver_type"], "s3");
    }
}

/// Follower target audit details preserve binding and connector identity under current translation keys.
#[test]
fn follower_target_details_use_current_translation_and_preserve_snapshot_fields() {
    for action in [
        AuditAction::FollowerStorageTargetCreate,
        AuditAction::FollowerStorageTargetUpdate,
        AuditAction::FollowerStorageTargetDelete,
    ] {
        let result=build_audit_presentation(action,AuditEntityType::RemoteStorageTarget,Some(1),Some("Stored target"),Some(r#"{"binding_id":7,"target_key":"rst_historical","driver_type":"asterdrive.storage.local"}"#)).unwrap();
        let detail = result.detail.unwrap();
        assert_eq!(detail.code, "follower_storage_target_changed");
        assert_eq!(detail.params["binding_id"], 7);
        assert_eq!(detail.params["target_key"], "rst_historical");
        assert_eq!(detail.params["driver_type"], "asterdrive.storage.local");
    }
}

#[test]
fn presentation_uses_server_target_for_server_lifecycle_actions() {
    let presentation = build_audit_presentation(
        AuditAction::ServerStart,
        AuditEntityType::SystemConfig,
        None,
        None,
        None,
    )
    .expect("presentation should be built");

    assert_eq!(presentation.summary.as_ref().unwrap().code, "server_start");
    assert_eq!(presentation.target.as_ref().unwrap().code, "server");
    assert!(presentation.detail.is_none());
}

#[test]
fn presentation_includes_reverify_detail_without_secret_material() {
    let presentation = build_audit_presentation(
        AuditAction::UserReverify,
        AuditEntityType::AuthSession,
        None,
        Some("alice"),
        Some(r#"{"method":"passkey","passkey_id":12}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "reverify_completed");
    assert_eq!(
        detail.params.get("method"),
        Some(&Value::String("passkey".to_string()))
    );
    assert_eq!(detail.params.get("passkey_id"), Some(&12.into()));
    assert_eq!(presentation.summary.as_ref().unwrap().code, "user_reverify");
}

#[test]
fn presentation_includes_passkey_counter_regression_detail() {
    let presentation = build_audit_presentation(
        AuditAction::UserPasskeyCounterRegression,
        AuditEntityType::Passkey,
        Some(12),
        Some("MacBook Touch ID"),
        Some(r#"{"passkey_id":12,"name":"MacBook Touch ID","sign_count":3}"#),
    )
    .expect("presentation should be built");

    let detail = presentation.detail.as_ref().unwrap();
    assert_eq!(detail.code, "passkey_counter_regression");
    assert_eq!(detail.params.get("passkey_id"), Some(&12.into()));
    assert_eq!(
        detail.params.get("name"),
        Some(&Value::String("MacBook Touch ID".to_string()))
    );
    assert_eq!(detail.params.get("sign_count"), Some(&3.into()));
    assert_eq!(
        presentation.summary.as_ref().unwrap().code,
        "user_passkey_counter_regression"
    );
}
