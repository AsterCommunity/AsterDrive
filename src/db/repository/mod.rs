//! 仓储层模块导出。

pub mod auth_once_state_repo;
pub mod auth_policy_repo;
pub mod auth_session_repo;
pub mod background_task_repo;
pub mod config_repo;
pub mod contact_verification_token_repo;
pub mod external_auth_email_verification_flow_repo;
pub mod external_auth_identity_repo;
pub mod external_auth_login_flow_repo;
pub mod external_auth_provider_repo;
pub mod file_create_idempotency_repo;
pub mod file_repo;
pub mod folder_repo;
pub mod folder_tree_operation_repo;
pub mod follower_enrollment_session_repo;
// TODO(1.0): legacy MFA and storage credential envelope reseal; remove when every supported upgrade
// path starts from a release that seals with MasterKey
pub mod legacy_envelope_repo;
pub mod lock_namespace_repo;
pub mod lock_repo;
pub mod managed_follower_repo;
pub mod master_binding_repo;
pub mod media_metadata_repo;
pub mod mfa_attempt_budget_repo;
pub mod mfa_email_code_repo;
pub mod mfa_factor_repo;
pub mod mfa_login_flow_repo;
pub mod mfa_recovery_code_repo;
pub mod mfa_totp_setup_flow_repo;
pub mod mfa_totp_used_step_repo;
pub mod observability_repo;
pub mod passkey_repo;
pub mod policy_group_repo;
pub mod policy_placement_repo;
pub mod policy_repo;
pub mod property_repo;
pub mod remote_storage_target_credential_repo;
pub mod remote_storage_target_repo;
pub mod remote_tunnel_owner_repo;
pub mod revision_repo;
pub mod search_repo;
pub mod share_repo;
pub mod storage_migration_checkpoint_repo;
pub mod storage_policy_authorization_flow_repo;
pub mod storage_policy_connector_credential_repo;
pub mod system_initialization_repo;
pub mod tag_repo;
pub mod team_member_repo;
pub mod team_repo;
pub mod upload_session_part_repo;
pub mod upload_session_repo;
pub mod user_email_claim_repo;
pub mod user_invitation_repo;
pub mod user_profile_repo;
pub mod user_repo;
pub mod webdav_account_repo;
pub mod wopi_session_repo;

pub mod workspace_activity_repo;

pub mod admin_content_access_repo;

pub(crate) mod task_resource_publication_repo;
