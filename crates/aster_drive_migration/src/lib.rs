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

use sea_orm_migration::sea_orm::{
    ConnectionTrait as SeaConnectionTrait, DatabaseConnection, DatabaseExecutor, DbBackend,
    Statement,
};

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
/// Migration name of the merged baseline schema; the anchor every supported
/// history starts from.
pub const BASELINE_MIGRATION_NAME: &str = "m20260512_000001_baseline_schema";

/// Migration lock namespace (also the MySQL named lock). It is a persistent deployment contract:
/// instances of different versions serialize on it, so it never changes.
pub(crate) const MIGRATION_LOCK_NAMESPACE: &str = "aster_drive:database_migrations";

const MIGRATION_TABLE: &str = "seaql_migrations";
const RESOURCE_LOCK_REFACTOR_MIGRATION: &str = "m20260803_000001_refactor_resource_locks";
const STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION: &str =
    "m20260803_000002_storage_policy_connector_configs";
const STORAGE_POLICY_CONNECTOR_CREDENTIALS_MIGRATION: &str =
    "m20260803_000003_add_storage_policy_connector_credentials";
const POSTGRES_MIGRATION_LOCK_KEY: i64 = 0x4153_5445_5244_5249;
const MYSQL_MIGRATION_LOCK_TIMEOUT_SECONDS: u64 = 300;
const APPLICATION_SCHEMA_SENTINELS: &[&str] = &["users", "storage_policies", "folders", "files"];

/// The product step [`run`] hands to Forge: guards the product history, applies the current
/// release line ([`CurrentMigrator`]) and validates SQLite foreign keys, all under the Forge
/// migration lock. Transaction scope is Forge's `run_product_migrations`' and sea-orm's per
/// backend; MySQL commits DDL statement by statement.
pub struct Migrator;

/// Ordered registry of every migration on the current release line.
pub struct CurrentMigrator;

/// Coarse classification of a database's migration history relative to the
/// current release line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationTrack {
    /// No migrations applied and no application schema objects exist.
    Empty,
    /// Applied history matches the current release line, including the recognized
    /// storage-refactor branch suffix.
    Current,
    /// History contains versions outside the current release line, or empty
    /// history over pre-existing application tables.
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

/// Snapshot of the applied migration table compared against the current release
/// line.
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

/// Why [`run`] failed. `Display` names the step only; print [`Self::operator_detail`] at startup
/// for the cause.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    /// The SQLite writer pool allows more than one connection, so the foreign-key pragma set
    /// before the run would not cover the migration connection.
    #[error(
        "SQLite migrations require a single-connection writer pool; configured maximum is \
         {max_connections}"
    )]
    SqliteWriterPool {
        /// The configured maximum.
        max_connections: u32,
    },
    /// Reading or setting the SQLite foreign-key state around the run failed.
    #[error("configuring the SQLite foreign-key state for the migrations failed")]
    SqliteForeignKeys(#[source] aster_forge_db::DriverError),
    /// The SQLite foreign-key state did not change as requested.
    #[error("the SQLite foreign-key state remained {actual} after requesting {requested}")]
    SqliteForeignKeyState {
        /// The requested state.
        requested: bool,
        /// The state the connection reports.
        actual: bool,
    },
    /// The Forge migrations, the product migrations or their verification failed.
    #[error("running the database migrations failed")]
    Migrations(#[source] aster_forge_db_migration::ForgeMigrationsError),
}

impl MigrationError {
    /// The full diagnostic, with the driver's own message. **For the operator at startup only
    /// (stderr or the startup log), never for a client:** it may quote SQL and values.
    #[must_use]
    pub fn operator_detail(&self) -> aster_forge_utils::error::OperatorDetail<'_> {
        match self {
            Self::Migrations(error) => error.operator_detail(),
            _ => aster_forge_utils::error::OperatorDetail::new(self),
        }
    }
}

/// The Forge domains AsterDrive uses, one migration set each. Dropping a domain whose entries
/// already ran is refused at startup as unknown Forge history.
pub fn forge_migrations() -> aster_forge_db_migration::ForgeMigrations {
    aster_forge_db_migration::ForgeMigrations::new()
        .extend(aster_forge_runtime::migrations())
        .extend(aster_forge_tasks::migrations())
        .extend(aster_forge_config::migrations())
        .extend(aster_forge_mail::migrations())
        .extend(aster_forge_audit::migrations())
}

/// Runs the pending Forge migrations, then AsterDrive's ([`Migrator`]), under the migration lock,
/// and verifies the Forge tables. The returned `ForgeReady` is what the Forge stores are built
/// from. Startup, the CLI and tests migrate through this.
///
/// SQLite runs with foreign keys disabled, set on the single writer connection before Forge
/// opens its transaction (SQLite ignores the pragma inside one), and restored afterwards.
///
/// # Errors
///
/// [`MigrationError`] names the failed step.
pub async fn run(
    database: &DatabaseConnection,
) -> Result<aster_forge_db_migration::ForgeReady, MigrationError> {
    if database.get_database_backend() != DbBackend::Sqlite {
        return run_locked(database).await;
    }
    let max_connections = database
        .get_sqlite_connection_pool()
        .options()
        .get_max_connections();
    if max_connections != 1 {
        return Err(MigrationError::SqliteWriterPool { max_connections });
    }
    let foreign_keys_enabled = sqlite_foreign_keys_enabled(database).await?;
    if let Err(error) = set_sqlite_foreign_keys(database, false).await {
        // Startup fails with the configuration error; the restore is best effort.
        if let Err(restore) = set_sqlite_foreign_keys(database, foreign_keys_enabled).await {
            tracing::warn!(error = %restore, "restoring the SQLite foreign-key state failed");
        }
        return Err(error);
    }
    let result = run_locked(database).await;
    let restored = set_sqlite_foreign_keys(database, foreign_keys_enabled).await;
    match (result, restored) {
        (Ok(ready), Ok(())) => Ok(ready),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(restore)) => {
            tracing::warn!(error = %restore, "restoring the SQLite foreign-key state failed");
            Err(error)
        }
    }
}

async fn run_locked(
    database: &DatabaseConnection,
) -> Result<aster_forge_db_migration::ForgeReady, MigrationError> {
    aster_forge_db_migration::run_product_migrations::<Migrator>(
        database,
        forge_migrations(),
        &database_migration_lock_options(),
    )
    .await
    .map_err(MigrationError::Migrations)
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        <CurrentMigrator as MigratorTrait>::migrations()
    }

    /// Forge runs this as the product step of [`run`]. It refuses histories outside the current
    /// release line before changing anything, then applies [`CurrentMigrator`] and checks SQLite
    /// foreign keys before the surrounding transaction commits.
    async fn up<'c, C>(db: C, steps: Option<u32>) -> Result<(), DbErr>
    where
        C: IntoSchemaManagerConnection<'c>,
    {
        let executor = db.into_database_executor();
        let history = inspect_migration_history(&executor).await?;
        // TODO(AF #401): the v0.7.3 upgrade floor folds into Forge's product-declared floor.
        if history.track == MigrationTrack::Unknown {
            return Err(migration_state_error(format!(
                "database contains unsupported migration versions: {}. Upgrade from a supported \
                 release line or restore a backup before continuing",
                unsupported_migration_versions_label(&history)
            )));
        }
        let validate_foreign_keys = !history.pending_current.is_empty();
        <CurrentMigrator as MigratorTrait>::up(reborrow(&executor), steps).await?;
        validate_sqlite_foreign_keys(&executor, validate_foreign_keys).await
    }
}

/// The same connection or transaction, borrowed again, so the guard and the migrator share it.
fn reborrow<'a>(executor: &'a DatabaseExecutor<'_>) -> DatabaseExecutor<'a> {
    match executor {
        DatabaseExecutor::Connection(connection) => DatabaseExecutor::Connection(connection),
        DatabaseExecutor::Transaction(transaction) => DatabaseExecutor::Transaction(transaction),
        DatabaseExecutor::OwnedTransaction(transaction) => {
            DatabaseExecutor::Transaction(transaction)
        }
    }
}

#[async_trait::async_trait]
impl MigratorTrait for CurrentMigrator {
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
        ]
    }
}

/// Returns the ordered migration names registered on the current release line.
pub fn current_migration_names() -> Vec<String> {
    <CurrentMigrator as MigratorTrait>::migrations()
        .into_iter()
        .map(|migration| migration.name().to_string())
        .collect()
}

/// Classifies the database migration history without changing schema.
///
/// Recognizes the storage-refactor branch suffix as current-line history; see
/// [`MigrationHistory`] for the resulting fields.
pub async fn inspect_migration_history<C>(db: &C) -> Result<MigrationHistory, DbErr>
where
    C: SeaConnectionTrait,
{
    let applied = applied_migrations(db, db.get_database_backend()).await?;
    let current_names = current_migration_names();

    let current_lookup = current_names
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();

    let unknown_applied = applied
        .iter()
        .filter(|name| !current_lookup.contains(name.as_str()))
        .cloned()
        .collect::<Vec<_>>();

    let is_current_prefix = applied.len() <= current_names.len()
        && applied
            .iter()
            .zip(current_names.iter())
            .all(|(applied_name, current_name)| applied_name == current_name);
    let is_supported_storage_refactor_history =
        is_storage_refactor_branch_history(&applied, &current_names);
    let is_supported_current_history = is_current_prefix || is_supported_storage_refactor_history;

    let pending_current = if is_supported_current_history {
        let applied_lookup = applied
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        current_names
            .iter()
            .filter(|name| !applied_lookup.contains(name.as_str()))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    // An empty history over application tables is unknown. The history table itself is no
    // signal: the migrator creates it before the product step runs.
    let track = if applied.is_empty() {
        if application_schema_exists(db).await? {
            MigrationTrack::Unknown
        } else {
            MigrationTrack::Empty
        }
    } else if unknown_applied.is_empty() && is_supported_current_history {
        MigrationTrack::Current
    } else {
        MigrationTrack::Unknown
    };

    Ok(MigrationHistory {
        track,
        applied,
        pending_current,
        unknown_applied,
    })
}

/// Recognize databases that ran the storage refactor branch before it merged master.
///
/// That branch appended its two storage-policy migrations directly after the July
/// migration tail, while master independently appended the resource-lock refactor at
/// the same boundary. Accept only that exact, ordered branch suffix; arbitrary gaps in
/// migration history remain unsupported.
fn is_storage_refactor_branch_history(applied: &[String], current: &[String]) -> bool {
    let Some(resource_lock_index) = current
        .iter()
        .position(|name| name == RESOURCE_LOCK_REFACTOR_MIGRATION)
    else {
        return false;
    };
    let branch_migrations = [
        STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        STORAGE_POLICY_CONNECTOR_CREDENTIALS_MIGRATION,
    ];
    let common_prefix = &current[..resource_lock_index];
    if applied.len() <= common_prefix.len()
        || applied.len() > common_prefix.len() + branch_migrations.len()
        || applied[..common_prefix.len()] != *common_prefix
    {
        return false;
    }

    let applied_branch_suffix = &applied[common_prefix.len()..];
    applied_branch_suffix
        .iter()
        .map(String::as_str)
        .eq(branch_migrations
            .into_iter()
            .take(applied_branch_suffix.len()))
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

// TODO(AF #402): the SQLite-safe product step (foreign keys off and restored, the
// `foreign_key_check`, the single-writer check) moves into Forge's `run_product_migrations`.
async fn set_sqlite_foreign_keys(
    database: &DatabaseConnection,
    enabled: bool,
) -> Result<(), MigrationError> {
    let pragma = if enabled {
        "PRAGMA foreign_keys = ON"
    } else {
        "PRAGMA foreign_keys = OFF"
    };
    database
        .execute_unprepared(pragma)
        .await
        .map_err(sqlite_foreign_keys_error)?;
    let actual = sqlite_foreign_keys_enabled(database).await?;
    if actual != enabled {
        return Err(MigrationError::SqliteForeignKeyState {
            requested: enabled,
            actual,
        });
    }
    Ok(())
}

async fn sqlite_foreign_keys_enabled(
    database: &DatabaseConnection,
) -> Result<bool, MigrationError> {
    let row = database
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .map_err(sqlite_foreign_keys_error)?
        .ok_or_else(|| {
            sqlite_foreign_keys_error(DbErr::RecordNotFound(
                "PRAGMA foreign_keys returned no row".to_string(),
            ))
        })?;
    Ok(row
        .try_get_by_index::<i64>(0)
        .map_err(sqlite_foreign_keys_error)?
        != 0)
}

fn sqlite_foreign_keys_error(error: DbErr) -> MigrationError {
    MigrationError::SqliteForeignKeys(aster_forge_db::DriverError::new(
        aster_forge_db::DriverStage::Operation,
        error,
    ))
}

/// The cross-process migration lock every AsterDrive migration run takes (a persistent deployment
/// contract: instances of different versions serialize on it).
pub fn database_migration_lock_options() -> aster_forge_db_migration::MigrationLockOptions {
    aster_forge_db_migration::MigrationLockOptions::new(MIGRATION_LOCK_NAMESPACE)
        .with_postgres_advisory_key(POSTGRES_MIGRATION_LOCK_KEY)
        .with_postgres_transaction(false)
        .with_mysql_timeout_seconds(MYSQL_MIGRATION_LOCK_TIMEOUT_SECONDS)
}

async fn validate_sqlite_foreign_keys<C>(database: &C, enabled: bool) -> Result<(), DbErr>
where
    C: SeaConnectionTrait,
{
    if !enabled || database.get_database_backend() != DbBackend::Sqlite {
        return Ok(());
    }
    let violations = database
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(migration_state_error(format!(
            "SQLite schema migrations introduced {} foreign-key violation(s)",
            violations.len()
        )))
    }
}

fn unsupported_migration_versions_label(history: &MigrationHistory) -> String {
    if !history.unknown_applied.is_empty() {
        history.unknown_applied.join(", ")
    } else if history.applied.is_empty() {
        "<empty migration history with existing schema objects>".to_string()
    } else {
        "<non-prefix migration history>".to_string()
    }
}

async fn application_schema_exists<C>(db: &C) -> Result<bool, DbErr>
where
    C: SeaConnectionTrait,
{
    for table_name in APPLICATION_SCHEMA_SENTINELS {
        if table_exists(db, db.get_database_backend(), table_name).await? {
            return Ok(true);
        }
    }

    Ok(false)
}

async fn applied_migrations<C>(db: &C, backend: DbBackend) -> Result<Vec<String>, DbErr>
where
    C: SeaConnectionTrait,
{
    if !table_exists(db, backend, MIGRATION_TABLE).await? {
        return Ok(Vec::new());
    }

    let sql = format!(
        "SELECT {} FROM {} ORDER BY {}",
        quote_ident(backend, "version"),
        quote_ident(backend, MIGRATION_TABLE),
        quote_ident(backend, "version")
    );
    let rows = db
        .query_all_raw(Statement::from_string(backend, sql))
        .await?;

    rows.into_iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}

async fn table_exists<C>(db: &C, backend: DbBackend, table_name: &str) -> Result<bool, DbErr>
where
    C: SeaConnectionTrait,
{
    let sql = match backend {
        DbBackend::Sqlite => format!(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = {}) THEN 1 ELSE 0 END",
            quote_literal(table_name)
        ),
        DbBackend::Postgres => format!(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_name = {}) THEN 1 ELSE 0 END",
            quote_literal(table_name)
        ),
        DbBackend::MySql => format!(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = {}) THEN 1 ELSE 0 END",
            quote_literal(table_name)
        ),
        _ => {
            return Err(migration_state_error(
                "unsupported database backend for migration table inspection".to_string(),
            ));
        }
    };

    let row = db
        .query_one_raw(Statement::from_string(backend, sql))
        .await?
        .ok_or_else(|| {
            migration_state_error("table existence query returned no rows".to_string())
        })?;

    if let Ok(value) = row.try_get_by_index::<i64>(0) {
        return Ok(value != 0);
    }
    if let Ok(value) = row.try_get_by_index::<i32>(0) {
        return Ok(value != 0);
    }
    if let Ok(value) = row.try_get_by_index::<bool>(0) {
        return Ok(value);
    }

    Err(migration_state_error(
        "failed to decode table existence query result".to_string(),
    ))
}

fn quote_ident(backend: DbBackend, ident: &str) -> String {
    match backend {
        DbBackend::MySql => format!("`{}`", ident.replace('`', "``")),
        DbBackend::Postgres | DbBackend::Sqlite => {
            format!("\"{}\"", ident.replace('"', "\"\""))
        }
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn migration_state_error(message: String) -> DbErr {
    DbErr::Custom(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm_migration::SchemaManager;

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

    async fn record_applied_migration(db: &DatabaseConnection, migration_name: &str) {
        db.execute_unprepared(&format!(
            "INSERT INTO seaql_migrations (version, applied_at) VALUES ({}, 1)",
            quote_literal(migration_name)
        ))
        .await
        .expect("branch migration history row should insert");
    }

    async fn setup_storage_refactor_branch_history(
        storage_migration_count: usize,
    ) -> DatabaseConnection {
        let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("SQLite migration fixture should connect");
        let resource_lock_index = current_migration_names()
            .iter()
            .position(|name| name == RESOURCE_LOCK_REFACTOR_MIGRATION)
            .expect("resource-lock migration should be registered");
        <CurrentMigrator as MigratorTrait>::up(
            &db,
            Some(
                <u32 as std::convert::TryFrom<usize>>::try_from(resource_lock_index)
                    .expect("migration count should fit u32"),
            ),
        )
        .await
        .expect("common migration prefix should apply");

        let manager = SchemaManager::new(&db);
        if storage_migration_count >= 1 {
            m20260803_000002_storage_policy_connector_configs::Migration
                .up(&manager)
                .await
                .expect("storage connector config migration should apply");
            record_applied_migration(&db, STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION).await;
        }
        if storage_migration_count >= 2 {
            m20260803_000003_add_storage_policy_connector_credentials::Migration
                .up(&manager)
                .await
                .expect("storage connector credential migration should apply");
            record_applied_migration(&db, STORAGE_POLICY_CONNECTOR_CREDENTIALS_MIGRATION).await;
        }
        db
    }

    async fn assert_storage_refactor_branch_history_upgrades(storage_migration_count: usize) {
        let db = setup_storage_refactor_branch_history(storage_migration_count).await;
        let history = inspect_migration_history(&db)
            .await
            .expect("branch migration history should inspect");
        assert_eq!(history.track, MigrationTrack::Current);
        assert_eq!(
            history.pending_current.first().map(String::as_str),
            Some(RESOURCE_LOCK_REFACTOR_MIGRATION)
        );
        assert_eq!(
            history.pending_current.len(),
            current_migration_names().len() - history.applied.len(),
            "resource-lock plus any storage branch tail not yet applied should remain pending"
        );

        run(&db)
            .await
            .expect("recognized storage refactor branch history should upgrade");
        let upgraded = inspect_migration_history(&db)
            .await
            .expect("upgraded migration history should inspect");
        assert_eq!(upgraded.track, MigrationTrack::Current);
        assert!(upgraded.pending_current.is_empty());
        assert_eq!(upgraded.applied, current_migration_names());
        assert!(
            SchemaManager::new(&db)
                .has_table("resource_lock_namespaces")
                .await
                .expect("resource-lock namespace table existence should query")
        );
    }

    #[tokio::test]
    async fn upgrades_branch_history_after_connector_config_migration_only() {
        assert_storage_refactor_branch_history_upgrades(1).await;
    }

    #[tokio::test]
    async fn upgrades_branch_history_after_both_storage_migrations() {
        assert_storage_refactor_branch_history_upgrades(2).await;
    }

    #[tokio::test]
    async fn sqlite_migrations_preserve_disabled_foreign_key_state() {
        let db = sea_orm_migration::sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("SQLite migration fixture should connect");
        db.execute_unprepared("PRAGMA foreign_keys = OFF")
            .await
            .expect("fixture should disable foreign keys");
        assert!(!sqlite_foreign_keys_enabled(&db).await.unwrap());

        run(&db).await.expect("fresh SQLite schema should migrate");

        assert!(
            !sqlite_foreign_keys_enabled(&db).await.unwrap(),
            "migration finalization should preserve an initially disabled state"
        );
    }
}
