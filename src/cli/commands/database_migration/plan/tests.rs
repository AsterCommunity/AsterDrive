//! Unit tests for the CLI database migration copy plan.

use std::collections::BTreeSet;

use super::{PRODUCT_TABLE_ORDER, copy_table_order};

#[test]
fn the_copy_starts_with_forge_tables_and_never_copies_retired_tables() {
    let order = copy_table_order().unwrap();
    let first_product = order
        .iter()
        .position(|table| *table == PRODUCT_TABLE_ORDER[0])
        .expect("the product tables follow the Forge tables");
    assert!(
        order[..first_product]
            .iter()
            .all(|table| table.starts_with("aster_forge_")),
        "{order:?}"
    );
    for expected in [
        "aster_forge_auth_accounts",
        "aster_forge_tasks",
        "aster_forge_system_config",
        "aster_forge_mail_outbox",
        "aster_forge_audit_logs",
    ] {
        assert!(order.contains(&expected), "missing Forge table {expected}");
    }
    for gone in [
        "users",
        "user_profiles",
        "auth_sessions",
        "external_auth_identities",
        "external_auth_login_flows",
        "external_auth_email_verification_flows",
        "background_tasks",
        "system_config",
        "mail_outbox",
        "runtime_leases",
        "scheduled_tasks",
        "audit_logs",
    ] {
        assert!(
            !order.contains(&gone),
            "{gone} is imported and dropped, not copied"
        );
    }
    let position = |table: &str| order.iter().position(|name| *name == table).unwrap();
    assert!(position("auth_session_extras") > position("account_profiles"));
    assert!(position("background_task_owners") > position("aster_forge_tasks"));
}

#[test]
fn the_product_table_plan_covers_the_entity_surface_exactly() {
    use aster_drive_model::entities::{
        account_profile, admin_content_access, auth_session_extras, blob_media_metadata,
        contact_verification_token, entity_property, external_auth_provider, file, file_blob,
        file_create_idempotency, file_revision, file_revision_history, file_revision_property,
        folder, folder_tree_operation_member, follower_enrollment_session, managed_follower,
        master_binding, mfa_attempt_budget, mfa_email_code, mfa_factor, mfa_login_flow,
        mfa_recovery_code, mfa_totp_setup_flow, mfa_totp_used_step, passkey, remote_request_nonce,
        remote_storage_target, remote_storage_target_credential, remote_tunnel_owner,
        resource_lock, resource_lock_namespace, share, storage_migration_checkpoint,
        storage_policy, storage_policy_authorization_flow, storage_policy_connector_credential,
        storage_policy_group, storage_policy_group_rule, storage_policy_group_rule_target, tag,
        task_resource_publication, team, team_member, upload_session, upload_session_part,
        user_email_claim, user_invitation, webdav_account, wopi_session, workspace_activity,
    };
    use sea_orm::EntityName;

    // FIXME: ⚠️ When adding an entity, add it to this list and to `PRODUCT_TABLE_ORDER`.
    // The migration that creates the table is already covered by
    // `tests/platform/schema_drift.rs`; this list only pins the copy plan to the entity
    // surface. Forge-owned tables are copied from `forge_migrations().tables()` ahead of
    // these product tables.
    let entity_tables: BTreeSet<&str> = [
        account_profile::Entity.table_name(),
        admin_content_access::Entity.table_name(),
        auth_session_extras::Entity.table_name(),
        blob_media_metadata::Entity.table_name(),
        contact_verification_token::Entity.table_name(),
        entity_property::Entity.table_name(),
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
        remote_request_nonce::Entity.table_name(),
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
        tag::Entity.table_name(),
        task_resource_publication::Entity.table_name(),
        team::Entity.table_name(),
        team_member::Entity.table_name(),
        upload_session::Entity.table_name(),
        upload_session_part::Entity.table_name(),
        user_email_claim::Entity.table_name(),
        user_invitation::Entity.table_name(),
        webdav_account::Entity.table_name(),
        wopi_session::Entity.table_name(),
        workspace_activity::Entity.table_name(),
    ]
    .into_iter()
    .collect();

    // The product-owned tables that are not SeaORM entities: the task ownership side table
    // and the one-time authentication state table live in migrations only (their Forge-owned
    // counterparts are Forge's).
    let migration_only_tables: BTreeSet<&str> = ["auth_once_states", "background_task_owners"]
        .into_iter()
        .collect();

    let plan_tables: BTreeSet<&str> = PRODUCT_TABLE_ORDER.iter().copied().collect();
    let expected: BTreeSet<&str> = entity_tables
        .union(&migration_only_tables)
        .copied()
        .collect();
    let missing_from_plan: Vec<_> = expected.difference(&plan_tables).collect();
    let stale_plan_entries: Vec<_> = plan_tables.difference(&expected).collect();
    assert!(
        missing_from_plan.is_empty() && stale_plan_entries.is_empty(),
        "PRODUCT_TABLE_ORDER and the entity surface diverged: \
         missing_from_plan={missing_from_plan:?}, stale_plan_entries={stale_plan_entries:?}"
    );
}
