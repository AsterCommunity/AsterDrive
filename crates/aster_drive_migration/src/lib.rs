//! AsterDrive 数据库迁移 crate 入口。
//!
//! Forge 拥有迁移锁、Forge 自有表的迁移与 schema 校验；本 crate 列表只登记产品迁移，按
//! Forge 的产品迁移入口在 Forge 条目之后执行，并保留 Drive 的基线升级下限语义。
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

use aster_forge_db::schema::ForgeReady;
use aster_forge_db_migration::{
    ForgeMigrationsError, ForgeMigrationsErrorKind, ProductContext, ProductHistory,
    inspect_product_history, run_product_migrations,
};
use sea_orm_migration::sea_orm::{ConnectionTrait as SeaConnectionTrait, DatabaseConnection};

mod coordination;
mod drive_accounts;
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
mod m20261217_000001_restore_completed_upload_sessions;
mod m20261226_000001_import_system_config;
mod m20261226_000002_discard_runtime_leases;
mod m20261226_000003_import_scheduled_tasks;
mod m20261226_000004_import_mail_outbox;
mod m20261226_000005_import_audit_logs;
mod m20261226_000006_forge_background_tasks;
mod m20261227_000001_import_accounts;
mod m20261227_000002_discard_legacy_auth_state;
mod m20261227_000003_import_external_identities;
mod m20261227_000004_session_extras;
mod m20261227_000005_remote_request_nonces;
mod m20261227_000006_import_totp_factors;
mod m20261227_000007_drop_user_invitations;
mod m20261228_000001_drop_user_email_claims;
mod m20261228_000003_add_name_keys;
mod m20261228_000004_byte_exact_columns;
mod m20261229_000001_external_auth_provider_policy;
mod m20261231_000001_seal_external_auth_client_secrets;
mod migration_context;
mod name_keys;
mod preflight;
pub mod provider_secrets;
mod totp_import;

/// Migration name of the merged baseline schema; the anchor every supported
/// history starts from.
pub const BASELINE_MIGRATION_NAME: &str = "m20260512_000001_baseline_schema";

pub use coordination::{
    MIGRATION_LOCK_NAMESPACE, PRODUCT_NAMESPACE, database_migration_lock_options, forge_migrations,
    system_clock,
};
pub use migration_context::MigrationContext;

/// SeaORM migrator entry point for AsterDrive product migrations.
///
/// `run` is the one production entry; `up` remains the stepping and test helper.
pub struct Migrator;

/// Legacy name of the product migration registry; identical to [`Migrator`].
pub type CurrentMigrator = Migrator;

/// Coarse classification of a database's migration history relative to the
/// current release line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationTrack {
    /// No migrations applied and no application schema objects exist.
    Empty,
    /// Applied history matches the current release line.
    Current,
    /// History contains versions outside the current release line, or empty
    /// history over pre-existing schema objects.
    Unknown,
}

impl MigrationTrack {
    /// Returns the stable lowercase label used in logs and CLI output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Current => "current",
            Self::Unknown => "unknown",
        }
    }
}

/// Snapshot of the applied migration table compared against the current release line.
#[derive(Debug, Clone)]
pub struct MigrationHistory {
    /// Coarse classification of the inspected database.
    pub track: MigrationTrack,
    /// Applied migration names in stored order.
    pub applied: Vec<String>,
    /// Current-line migrations not yet applied; empty when the history is
    /// unsupported.
    pub pending_current: Vec<String>,
    /// Applied migration names outside the current release line.
    pub unknown_applied: Vec<String>,
    /// Why Forge refused the history, for diagnostics; `None` when the history is
    /// supported.
    pub refusal: Option<String>,
}

impl MigrationHistory {
    /// Returns the pending current-line migrations; empty when the history is
    /// unsupported.
    pub fn effective_pending(&self) -> &[String] {
        &self.pending_current
    }

    /// Whether the database applied any migration outside the current release line.
    pub fn has_unknown_applied(&self) -> bool {
        !self.unknown_applied.is_empty()
    }
}

impl Migrator {
    /// Runs the pending Forge migrations, then Drive's own, under the cross-process migration
    /// lock, and returns the verified [`ForgeReady`] the Forge stores are connected from.
    ///
    /// Startup and the migration command call this; tools that only need the schema result use
    /// it as well.
    ///
    /// # Errors
    ///
    /// [`ForgeMigrationsError`] naming the failed step; print `operator_detail()` for the
    /// operator at startup and never into a client response.
    pub async fn run(
        database: &DatabaseConnection,
        context: MigrationContext,
    ) -> Result<ForgeReady, ForgeMigrationsError> {
        let options = database_migration_lock_options()
            .with_product_context(ProductContext::new(context.clone()));
        run_product_migrations::<Self>(database, forge_migrations(), &options, context.clock())
            .await
    }

    /// Applies pending migrations for tools and tests that do not need a [`ForgeReady`].
    ///
    /// `steps` with a Some count applies that many product migrations directly for stepping
    /// tests; `None` runs the full Forge and product migration entry with the system clock.
    #[expect(
        clippy::disallowed_methods,
        reason = "stepping tools and tests apply a bounded number of product migrations directly; full runs use run_product_migrations"
    )]
    pub async fn up(database: &DatabaseConnection, steps: Option<u32>) -> Result<(), DbErr> {
        match steps {
            Some(step_count) => <Self as MigratorTrait>::up(database, Some(step_count)).await,
            None => Self::run(
                database,
                MigrationContext::without_master_key(system_clock()),
            )
            .await
            .map(|_ready| ())
            .map_err(|error| DbErr::Migration(error.to_string())),
        }
    }
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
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
            Box::new(m20260817_000001_add_remote_binding_control_state::Migration),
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
            Box::new(m20261217_000001_restore_completed_upload_sessions::Migration),
            Box::new(m20261226_000001_import_system_config::Migration),
            Box::new(m20261226_000002_discard_runtime_leases::Migration),
            Box::new(m20261226_000003_import_scheduled_tasks::Migration),
            Box::new(m20261226_000004_import_mail_outbox::Migration),
            Box::new(m20261226_000005_import_audit_logs::Migration),
            Box::new(m20261226_000006_forge_background_tasks::Migration),
            Box::new(m20261227_000001_import_accounts::Migration),
            Box::new(m20261227_000002_discard_legacy_auth_state::Migration),
            Box::new(m20261227_000003_import_external_identities::Migration),
            Box::new(m20261227_000004_session_extras::Migration),
            Box::new(m20261227_000005_remote_request_nonces::Migration),
            Box::new(m20261227_000006_import_totp_factors::Migration),
            Box::new(m20261227_000007_drop_user_invitations::Migration),
            Box::new(m20261228_000001_drop_user_email_claims::Migration),
            Box::new(m20261228_000003_add_name_keys::Migration),
            Box::new(m20261228_000004_byte_exact_columns::Migration),
            Box::new(m20261229_000001_external_auth_provider_policy::Migration),
            Box::new(m20261231_000001_seal_external_auth_client_secrets::Migration),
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

/// Classifies the database's migration history without changing schema, using Forge's one
/// classification (the same check `run` performs under the lock).
///
/// A refused history is reported as [`MigrationTrack::Unknown`] with its reason; a database
/// whose history cannot be read returns an error.
pub async fn inspect_migration_history<C>(db: &C) -> Result<MigrationHistory, DbErr>
where
    C: SeaConnectionTrait,
{
    let options = database_migration_lock_options();
    let history = match inspect_product_history::<Migrator, C>(db, &options).await {
        Ok(history) => history,
        Err(error) => return refused_history(error),
    };

    Ok(match history {
        ProductHistory::Empty { pending } => MigrationHistory {
            track: MigrationTrack::Empty,
            applied: Vec::new(),
            pending_current: pending,
            unknown_applied: Vec::new(),
            refusal: None,
        },
        ProductHistory::Current { applied, pending } => MigrationHistory {
            track: MigrationTrack::Current,
            applied,
            pending_current: pending,
            unknown_applied: Vec::new(),
            refusal: None,
        },
    })
}

fn refused_history(error: ForgeMigrationsError) -> Result<MigrationHistory, DbErr> {
    if error.kind() != ForgeMigrationsErrorKind::RefusedHistory {
        return Err(DbErr::Migration(error.to_string()));
    }
    let (unknown_applied, refusal) = match &error {
        ForgeMigrationsError::UnknownProductHistory(unknown) => (unknown.unknown.clone(), None),
        ForgeMigrationsError::UnanchoredProductHistory(_) => (
            Vec::new(),
            Some("empty migration history with existing schema objects".to_string()),
        ),
        ForgeMigrationsError::BelowUpgradeFloor(_) | ForgeMigrationsError::ProductHistoryGap(_) => {
            (Vec::new(), Some("non-prefix migration history".to_string()))
        }
        ForgeMigrationsError::Assembly(_)
        | ForgeMigrationsError::UnknownHistory(_)
        | ForgeMigrationsError::UnrecordedAfterRun(_)
        | ForgeMigrationsError::History(_)
        | ForgeMigrationsError::Lock(_)
        | ForgeMigrationsError::PreflightRefused(_)
        | ForgeMigrationsError::Preflight(_)
        | ForgeMigrationsError::PreflightUnfit(_)
        | ForgeMigrationsError::ForgeEntries(_)
        | ForgeMigrationsError::ProductMigrations(_)
        | ForgeMigrationsError::Schema(_)
        | ForgeMigrationsError::UnknownUpgradeFloor(_)
        | ForgeMigrationsError::ProductHistory(_)
        | ForgeMigrationsError::SqliteWriterPool { .. }
        | ForgeMigrationsError::SqliteForeignKeys(_)
        | ForgeMigrationsError::SqliteForeignKeyState { .. }
        | ForgeMigrationsError::ForeignKeyViolations(_) => (Vec::new(), Some(error.to_string())),
    };
    Ok(MigrationHistory {
        track: MigrationTrack::Unknown,
        applied: Vec::new(),
        pending_current: Vec::new(),
        unknown_applied,
        refusal,
    })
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

    #[tokio::test]
    async fn fresh_sqlite_database_runs_forge_and_product_migrations() {
        let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("SQLite fixture should connect");

        let ready = Migrator::run(&db, MigrationContext::without_master_key(system_clock()))
            .await
            .expect("fresh SQLite schema should migrate");
        assert!(!ready.tables().is_empty());

        let history = inspect_migration_history(&db)
            .await
            .expect("migrated history should inspect");
        assert_eq!(history.track, MigrationTrack::Current);
        assert!(history.pending_current.is_empty());
        assert!(history.unknown_applied.is_empty());
        assert_eq!(history.applied, current_migration_names());

        let manager = SchemaManager::new(&db);
        for table in [
            "aster_forge_runtime_leases",
            "aster_forge_scheduled_tasks",
            "aster_forge_tasks",
            "aster_forge_system_config",
            "aster_forge_mail_outbox",
            "aster_forge_audit_logs",
            "aster_forge_auth_accounts",
            "aster_forge_auth_sessions",
            "aster_forge_auth_verification_tokens",
            "aster_forge_auth_verification_cooldowns",
            "aster_forge_auth_totp_factors",
            "aster_forge_auth_recovery_codes",
            "aster_forge_external_auth_identities",
            "aster_forge_external_auth_login_flows",
            "aster_forge_external_auth_pending_flows",
            "account_profiles",
            "background_task_owners",
            "auth_session_extras",
        ] {
            assert!(
                manager.has_table(table).await.unwrap(),
                "Forge migration set and the auth adoption migrations should create {table}"
            );
        }
        for legacy in [
            "system_config",
            "audit_logs",
            "mail_outbox",
            "runtime_leases",
            "scheduled_tasks",
            "background_tasks",
            "users",
            "user_profiles",
            "user_invitations",
            "auth_sessions",
            "external_auth_identities",
        ] {
            assert!(
                !manager.has_table(legacy).await.unwrap(),
                "the import migrations should drop legacy table {legacy}"
            );
        }
    }

    #[tokio::test]
    async fn fresh_sqlite_migrations_are_idempotent() {
        let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("SQLite fixture should connect");
        Migrator::run(&db, MigrationContext::without_master_key(system_clock()))
            .await
            .expect("first run should migrate");
        Migrator::run(&db, MigrationContext::without_master_key(system_clock()))
            .await
            .expect("second run should be a no-op");
        let history = inspect_migration_history(&db).await.unwrap();
        assert_eq!(history.applied, current_migration_names());
    }
}
