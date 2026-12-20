//! Unit tests for the CLI database migration copy plan.

use std::collections::BTreeSet;

use super::COPY_TABLE_ORDER;

#[test]
fn the_copy_table_plan_covers_the_entity_surface_exactly() {
    use aster_drive_model::entities::{
        admin_content_access, audit_log, auth_once_state, auth_session, background_task,
        blob_media_metadata, contact_verification_token, entity_property,
        external_auth_email_verification_flow, external_auth_identity, external_auth_login_flow,
        external_auth_provider, file, file_blob, file_create_idempotency, file_revision,
        file_revision_history, file_revision_property, folder, folder_tree_operation_member,
        follower_enrollment_session, managed_follower, master_binding, mfa_attempt_budget,
        mfa_email_code, mfa_factor, mfa_login_flow, mfa_recovery_code, mfa_totp_setup_flow,
        mfa_totp_used_step, passkey, remote_storage_target, remote_storage_target_credential,
        remote_tunnel_owner, resource_lock, resource_lock_namespace, share,
        storage_migration_checkpoint, storage_policy, storage_policy_authorization_flow,
        storage_policy_connector_credential, storage_policy_group, storage_policy_group_rule,
        storage_policy_group_rule_target, tag, task_resource_publication, team, team_member,
        upload_session, upload_session_part, user, user_email_claim, user_invitation, user_profile,
        webdav_account, wopi_session, workspace_activity,
    };
    use sea_orm::EntityName;

    // FIXME: ⚠️ When adding an entity, add it to this list and to `COPY_TABLE_ORDER`.
    // The migration that creates the table is already covered by
    // `tests/platform/schema_drift.rs`; this list only pins the copy plan to the entity
    // surface. The Forge-owned entities (`aster_forge_db::*`) sit in the same plan
    // because their tables are created by Drive migrations and copied by the CLI.
    let entity_tables: BTreeSet<&str> = [
        admin_content_access::Entity.table_name(),
        audit_log::Entity.table_name(),
        auth_once_state::Entity.table_name(),
        auth_session::Entity.table_name(),
        background_task::Entity.table_name(),
        blob_media_metadata::Entity.table_name(),
        contact_verification_token::Entity.table_name(),
        entity_property::Entity.table_name(),
        external_auth_email_verification_flow::Entity.table_name(),
        external_auth_identity::Entity.table_name(),
        external_auth_login_flow::Entity.table_name(),
        external_auth_provider::Entity.table_name(),
        file::Entity.table_name(),
        file_blob::Entity.table_name(),
        file_create_idempotency::Entity.table_name(),
        file_revision::Entity.table_name(),
        file_revision_history::Entity.table_name(),
        file_revision_property::Entity.table_name(),
        folder::Entity.table_name(),
        folder_tree_operation_member::Entity.table_name(),
        follower_enrollment_session::Entity.table_name(),
        aster_forge_db::mail_outbox::Entity.table_name(),
        managed_follower::Entity.table_name(),
        master_binding::Entity.table_name(),
        mfa_attempt_budget::Entity.table_name(),
        mfa_email_code::Entity.table_name(),
        mfa_factor::Entity.table_name(),
        mfa_login_flow::Entity.table_name(),
        mfa_recovery_code::Entity.table_name(),
        mfa_totp_setup_flow::Entity.table_name(),
        mfa_totp_used_step::Entity.table_name(),
        passkey::Entity.table_name(),
        remote_storage_target::Entity.table_name(),
        remote_storage_target_credential::Entity.table_name(),
        remote_tunnel_owner::Entity.table_name(),
        resource_lock::Entity.table_name(),
        resource_lock_namespace::Entity.table_name(),
        share::Entity.table_name(),
        storage_migration_checkpoint::Entity.table_name(),
        storage_policy::Entity.table_name(),
        storage_policy_authorization_flow::Entity.table_name(),
        storage_policy_connector_credential::Entity.table_name(),
        storage_policy_group::Entity.table_name(),
        storage_policy_group_rule::Entity.table_name(),
        storage_policy_group_rule_target::Entity.table_name(),
        aster_forge_db::system_config::Entity.table_name(),
        aster_forge_db::runtime_lease::Entity.table_name(),
        aster_forge_db::scheduled_task::Entity.table_name(),
        tag::Entity.table_name(),
        task_resource_publication::Entity.table_name(),
        team::Entity.table_name(),
        team_member::Entity.table_name(),
        upload_session::Entity.table_name(),
        upload_session_part::Entity.table_name(),
        user::Entity.table_name(),
        user_email_claim::Entity.table_name(),
        user_invitation::Entity.table_name(),
        user_profile::Entity.table_name(),
        webdav_account::Entity.table_name(),
        wopi_session::Entity.table_name(),
        workspace_activity::Entity.table_name(),
    ]
    .into_iter()
    .collect();

    let plan_tables: BTreeSet<&str> = COPY_TABLE_ORDER.iter().copied().collect();
    let missing_from_plan: Vec<_> = entity_tables.difference(&plan_tables).collect();
    let stale_plan_entries: Vec<_> = plan_tables.difference(&entity_tables).collect();
    assert!(
        missing_from_plan.is_empty() && stale_plan_entries.is_empty(),
        "COPY_TABLE_ORDER and the SeaORM entity surface diverged: \
         missing_from_plan={missing_from_plan:?}, stale_plan_entries={stale_plan_entries:?}"
    );
}
