//! 数据库迁移 crate 入口。
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

pub use sea_orm_migration::prelude::*;

use sea_orm_migration::sea_orm::DatabaseConnection;

mod m20260512_000001_baseline_schema;
mod m20260515_000001_add_passkeys;
mod m20260517_000001_add_external_auth;
mod m20260518_000001_add_file_type_filters;
mod m20260518_000002_expand_audit_entity_type;
mod m20260519_000001_expand_background_task_display_name;
mod m20260520_000001_add_blob_media_metadata;
mod m20260523_000001_add_mfa;
mod m20260526_000001_add_upload_session_frontend_client;
mod m20260526_000002_add_mfa_email_codes;
mod m20260527_000001_add_storage_migration_checkpoints;
mod m20260528_000001_add_storage_migration_opaque_rename_count;
mod m20260529_000001_add_remote_node_transport;
mod m20260530_000001_add_webdav_account_team_scope;
mod m20260601_000001_add_system_config_visibility;
mod m20260601_000002_add_background_task_runtime_json;
mod m20260604_000001_allow_shared_webdav_locks;
mod m20260606_000001_add_external_auth_provider_options;
mod m20260607_000001_add_user_invitations;
mod m20260608_000001_add_tags;
mod m20260610_000001_add_user_must_change_password;
mod m20260612_000001_add_storage_policy_credentials;
mod m20260618_000001_rename_upload_session_object_fields;
mod m20260619_000001_add_storage_connector_application_configs;
mod m20260620_000001_enforce_json_text_not_null;
mod m20260704_000001_rename_managed_ingress_profiles_to_remote_storage_targets;
mod m20260704_000002_add_remote_storage_target_key_to_storage_policies;
mod m20260705_000001_drop_remote_storage_target_max_file_size;
mod m20260712_000001_align_forge_audit_contract;
mod m20260712_000002_add_forge_audit_query_indexes;
mod m20260712_000003_align_forge_system_config_contract;
mod m20260712_000004_align_forge_mail_outbox_contract;
mod m20260713_000001_runtime_leases;
mod m20260713_000002_background_task_dedupe_key;
mod m20260713_000003_scheduled_tasks;
mod m20260716_000001_bind_external_auth_login_flows;
mod m20260717_000001_add_upload_session_kind;
mod m20260719_000001_add_upload_provider_session;
mod m20260723_000001_require_upload_session_kind;
mod m20260725_000001_remote_tunnel_owners;
mod m20260728_000001_provider_relay_resumable_upload;
mod m20260803_000001_refactor_resource_locks;
mod m20260803_000002_storage_policy_connector_configs;
mod m20260803_000003_add_storage_policy_connector_credentials;
mod m20260805_000001_allow_connector_policy_writes_with_legacy_schema;
mod m20260810_000001_folder_tree_operation_members;
mod m20260813_000001_canonical_file_revision_ledger;
mod m20260815_000001_virtual_empty_file_blobs;
mod m20260817_000001_add_remote_binding_control_state;
mod m20260820_000001_remove_storage_policy_legacy;
mod m20260821_000001_rename_remote_node_telemetry;
mod m20260825_000001_storage_placement_profiles;
mod m20260825_000002_upload_session_placement_binding;
mod m20260901_000001_upload_session_mime_type;
mod m20260901_000002_upload_session_folder_status_index;
mod m20260902_000001_remote_target_connector_contract;
mod m20260912_000001_folder_tree_keyset_indexes;
mod m20260913_000001_external_auth_callback_mode;
mod m20260917_000001_folder_icons;
mod m20261016_000001_metrics_backlog_observations;
mod m20261024_000001_add_mfa_totp_used_steps;
mod m20261030_000001_workspace_activities;
mod m20261030_000002_admin_content_access;
mod m20261031_000001_task_resource_publications;
mod m20261102_000001_obs_use_cname;
mod m20261103_000001_cos_download_delivery;
mod m20261104_000001_qiniu_native;
mod m20261105_000001_remove_expired_storage_compat;
mod m20261105_000002_remote_target_audit_names;
mod m20261107_000001_bind_external_recovery;
mod m20261107_000002_auth_once_states;
mod m20261107_000003_mfa_attempt_budgets;
mod m20261127_000001_add_webdav_account_access_mode;
mod m20261130_000001_user_email_claims;
mod m20261130_000002_retire_claimed_blobs_from_dedup_key;
// TODO(1.0): the Forge table imports (m20261208_000001..=000005) copy pre-adoption tables into
// Forge's and use `aster_forge_*::legacy`; remove when the migration history is squashed into a
// 1.0 baseline past the AsterForge 0.1.0-beta.1 release.
mod m20261208_000001_import_forge_runtime_leases;
mod m20261208_000002_import_forge_scheduled_tasks;
mod m20261208_000003_import_forge_system_config;
mod m20261208_000004_import_forge_mail_outbox;
mod m20261208_000005_import_forge_audit_logs;
mod m20261208_000006_add_user_public_ids;
mod m20261209_000002_confirmed_email_ownership;
mod m20261209_000003_auth_mail_requests;
mod m20261209_000004_canonical_account_identities;

/// Migration name of the merged baseline schema; the anchor every supported
/// history starts from.
pub const BASELINE_MIGRATION_NAME: &str = "m20260512_000001_baseline_schema";

/// The oldest release a database upgrades from: v0.7.3, named by the last migration it applied.
/// [`run`] refuses an older product history before any change, and Forge's
/// `inspect_product_history` reports it (`ForgeMigrationsError::BelowUpgradeFloor`).
pub const UPGRADE_FLOOR: aster_forge_db_migration::UpgradeFloor =
    aster_forge_db_migration::UpgradeFloor::new(
        "m20261127_000001_add_webdav_account_access_mode",
        "v0.7.3",
    );

/// Migration lock namespace (also the MySQL named lock). It is a persistent deployment contract:
/// instances of different versions serialize on it, so it never changes.
pub(crate) const MIGRATION_LOCK_NAMESPACE: &str = "aster_drive:database_migrations";

const POSTGRES_MIGRATION_LOCK_KEY: i64 = 0x4153_5445_5244_5249;
const MYSQL_MIGRATION_LOCK_TIMEOUT_SECONDS: u64 = 300;
/// Tables of an existing installation: an empty product history over any of them is refused
/// (Forge's `UnanchoredProductHistory`) instead of running the baseline over them.
const EXISTING_INSTALL_MARKERS: &[&str] = &["users", "storage_policies", "folders", "files"];

/// AsterDrive's migrations, in order. [`run`] hands it to Forge's `run_product_migrations`, which
/// applies it after the Forge entries under the migration lock, with the upgrade floor and (on
/// SQLite) foreign keys off and checked. Transaction scope is Forge's and sea-orm's per backend;
/// MySQL commits DDL statement by statement.
pub struct Migrator;

/// The Forge domains AsterDrive uses, one migration set each. Dropping a domain whose entries
/// already ran is refused at startup as unknown Forge history.
pub fn forge_migrations() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_runtime::migrations())
        .extend(aster_forge_tasks::migrations())
        .extend(aster_forge_config::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
        .extend(aster_forge_auth::verification::migrations())
}

/// Runs the pending Forge migrations, then AsterDrive's ([`Migrator`]), under the migration lock,
/// and verifies the Forge tables. The returned `ForgeReady` is what the Forge stores are built
/// from. Startup, the CLI and tests migrate through this.
///
/// # Errors
///
/// `ForgeMigrationsError` names the failed step; its `operator_detail` carries the cause.
pub async fn run(
    database: &DatabaseConnection,
) -> Result<aster_forge_db_migration::ForgeReady, aster_forge_db_migration::ForgeMigrationsError> {
    aster_forge_db_migration::run_product_migrations::<Migrator>(
        database,
        forge_migrations(),
        &database_migration_lock_options(),
    )
    .await
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    /// Register the ordered historical upgrades and current compatibility cleanup steps.
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260512_000001_baseline_schema::Migration),
            Box::new(m20260515_000001_add_passkeys::Migration),
            Box::new(m20260517_000001_add_external_auth::Migration),
            Box::new(m20260518_000001_add_file_type_filters::Migration),
            Box::new(m20260518_000002_expand_audit_entity_type::Migration),
            Box::new(m20260519_000001_expand_background_task_display_name::Migration),
            Box::new(m20260520_000001_add_blob_media_metadata::Migration),
            Box::new(m20260523_000001_add_mfa::Migration),
            Box::new(m20260526_000001_add_upload_session_frontend_client::Migration),
            Box::new(m20260526_000002_add_mfa_email_codes::Migration),
            Box::new(m20260527_000001_add_storage_migration_checkpoints::Migration),
            Box::new(m20260528_000001_add_storage_migration_opaque_rename_count::Migration),
            Box::new(m20260529_000001_add_remote_node_transport::Migration),
            Box::new(m20260530_000001_add_webdav_account_team_scope::Migration),
            Box::new(m20260601_000001_add_system_config_visibility::Migration),
            Box::new(m20260601_000002_add_background_task_runtime_json::Migration),
            Box::new(m20260604_000001_allow_shared_webdav_locks::Migration),
            Box::new(m20260606_000001_add_external_auth_provider_options::Migration),
            Box::new(m20260607_000001_add_user_invitations::Migration),
            Box::new(m20260608_000001_add_tags::Migration),
            Box::new(m20260610_000001_add_user_must_change_password::Migration),
            Box::new(m20260612_000001_add_storage_policy_credentials::Migration),
            Box::new(m20260618_000001_rename_upload_session_object_fields::Migration),
            Box::new(m20260619_000001_add_storage_connector_application_configs::Migration),
            Box::new(m20260620_000001_enforce_json_text_not_null::Migration),
            Box::new(
                m20260704_000001_rename_managed_ingress_profiles_to_remote_storage_targets::Migration,
            ),
            Box::new(
                m20260704_000002_add_remote_storage_target_key_to_storage_policies::Migration,
            ),
            Box::new(m20260705_000001_drop_remote_storage_target_max_file_size::Migration),
            Box::new(m20260712_000001_align_forge_audit_contract::Migration),
            Box::new(m20260712_000002_add_forge_audit_query_indexes::Migration),
            Box::new(m20260712_000003_align_forge_system_config_contract::Migration),
            Box::new(m20260712_000004_align_forge_mail_outbox_contract::Migration),
            Box::new(m20260713_000001_runtime_leases::Migration),
            Box::new(m20260713_000002_background_task_dedupe_key::Migration),
            Box::new(m20260713_000003_scheduled_tasks::Migration),
            Box::new(m20260716_000001_bind_external_auth_login_flows::Migration),
            Box::new(m20260717_000001_add_upload_session_kind::Migration),
            Box::new(m20260719_000001_add_upload_provider_session::Migration),
            Box::new(m20260723_000001_require_upload_session_kind::Migration),
            Box::new(m20260725_000001_remote_tunnel_owners::Migration),
            Box::new(m20260728_000001_provider_relay_resumable_upload::Migration),
            Box::new(m20260803_000001_refactor_resource_locks::Migration),
            Box::new(m20260803_000002_storage_policy_connector_configs::Migration),
            Box::new(m20260803_000003_add_storage_policy_connector_credentials::Migration),
            Box::new(
                m20260805_000001_allow_connector_policy_writes_with_legacy_schema::Migration,
            ),
            Box::new(m20260810_000001_folder_tree_operation_members::Migration),
            Box::new(m20260813_000001_canonical_file_revision_ledger::Migration),
            Box::new(m20260815_000001_virtual_empty_file_blobs::Migration),
            Box::new(
                m20260817_000001_add_remote_binding_control_state::Migration,
            ),
            Box::new(m20260820_000001_remove_storage_policy_legacy::Migration),
            Box::new(m20260821_000001_rename_remote_node_telemetry::Migration),
            Box::new(m20260825_000001_storage_placement_profiles::Migration),
            Box::new(m20260825_000002_upload_session_placement_binding::Migration),
            Box::new(m20260901_000001_upload_session_mime_type::Migration),
            Box::new(m20260901_000002_upload_session_folder_status_index::Migration),
            Box::new(m20260902_000001_remote_target_connector_contract::Migration),
            Box::new(m20260912_000001_folder_tree_keyset_indexes::Migration),
            Box::new(m20260913_000001_external_auth_callback_mode::Migration),
            Box::new(m20260917_000001_folder_icons::Migration),
            Box::new(m20261016_000001_metrics_backlog_observations::Migration),
            Box::new(m20261024_000001_add_mfa_totp_used_steps::Migration),
            Box::new(m20261030_000001_workspace_activities::Migration),
            Box::new(m20261030_000002_admin_content_access::Migration),
            Box::new(m20261031_000001_task_resource_publications::Migration),
            Box::new(m20261102_000001_obs_use_cname::Migration),
            Box::new(m20261103_000001_cos_download_delivery::Migration),
            Box::new(m20261104_000001_qiniu_native::Migration),
            Box::new(m20261105_000001_remove_expired_storage_compat::Migration),
            Box::new(m20261105_000002_remote_target_audit_names::Migration),
            Box::new(m20261107_000001_bind_external_recovery::Migration),
            Box::new(m20261107_000002_auth_once_states::Migration),
            Box::new(m20261107_000003_mfa_attempt_budgets::Migration),
            Box::new(m20261127_000001_add_webdav_account_access_mode::Migration),
            Box::new(m20261130_000001_user_email_claims::Migration),
            Box::new(m20261130_000002_retire_claimed_blobs_from_dedup_key::Migration),
            Box::new(m20261208_000001_import_forge_runtime_leases::Migration),
            Box::new(m20261208_000002_import_forge_scheduled_tasks::Migration),
            Box::new(m20261208_000003_import_forge_system_config::Migration),
            Box::new(m20261208_000004_import_forge_mail_outbox::Migration),
            Box::new(m20261208_000005_import_forge_audit_logs::Migration),
            Box::new(m20261208_000006_add_user_public_ids::Migration),
            Box::new(m20261209_000002_confirmed_email_ownership::Migration),
            Box::new(m20261209_000003_auth_mail_requests::Migration),
            Box::new(m20261209_000004_canonical_account_identities::Migration),
        ]
    }
}

/// Returns the ordered migration names registered on the current release line.
pub fn current_migration_names() -> Vec<String> {
    <Migrator as MigratorTrait>::migrations()
        .into_iter()
        .map(|migration| migration.name().to_string())
        .collect()
}

/// The product upgrade needs its runtime encryption key and performs online provider
/// verification before replacing legacy Kodo values. Schema-only tools never guess it.
pub async fn qiniu_online_upgrade_schema_ready(
    database: &DatabaseConnection,
) -> Result<bool, DbErr> {
    let manager = SchemaManager::new(database);
    for table in [
        "storage_policies",
        "remote_storage_targets",
        "storage_policy_connector_credentials",
        "remote_storage_target_credentials",
        "background_tasks",
        "upload_sessions",
    ] {
        if !manager.has_table(table).await? {
            return Ok(false);
        }
    }
    Ok(manager
        .has_column("storage_policies", "connector_id")
        .await?
        && manager
            .has_column("remote_storage_targets", "connector_config")
            .await?)
}

/// The cross-process migration lock every AsterDrive migration run takes (a persistent deployment
/// contract: instances of different versions serialize on it).
pub fn database_migration_lock_options() -> aster_forge_db_migration::MigrationLockOptions {
    aster_forge_db_migration::MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE)
        .with_postgres_advisory_key(POSTGRES_MIGRATION_LOCK_KEY)
        .with_postgres_transaction(false)
        .with_mysql_timeout_seconds(MYSQL_MIGRATION_LOCK_TIMEOUT_SECONDS)
        .with_upgrade_floor(UPGRADE_FLOOR)
        .with_existing_install_markers(EXISTING_INSTALL_MARKERS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_migrations_do_not_install_a_global_version_gate() {
        let source = include_str!("lib.rs");
        let gate_symbol = ["ensure", "supported", "database", "server"].join("_");
        let minimum_symbol = ["MINIMUM", "MYSQL", "VERSION"].join("_");
        let version_query = ["SELECT", "VERSION()"].join(" ");

        assert!(!source.contains(&gate_symbol));
        assert!(!source.contains(&minimum_symbol));
        assert!(!source.contains(&version_query));
    }

    #[test]
    fn mysql_property_case_projection_avoids_version_specific_ddl() {
        let source = include_str!("m20260813_000001_canonical_file_revision_ledger.rs");
        assert!(!source.contains("VIRTUAL INVISIBLE"));
        assert!(!source.contains("ALGORITHM=INSTANT"));
    }

    #[test]
    fn upgrade_floor_is_the_last_v0_7_3_migration_on_the_current_line() {
        let names = current_migration_names();
        let floor = names
            .iter()
            .position(|name| name == UPGRADE_FLOOR.migration())
            .expect("the floor names a registered migration");
        assert_eq!(UPGRADE_FLOOR.release(), "v0.7.3");
        assert_eq!(
            names[floor + 1],
            "m20261130_000001_user_email_claims",
            "the first migration after v0.7.3 follows the floor"
        );
    }
}
