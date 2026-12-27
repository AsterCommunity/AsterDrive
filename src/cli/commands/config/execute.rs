//! Config use cases, transaction boundaries and post-commit reload delivery.
use super::{
    args::ConfigCommand,
    interaction,
    model::{ConfigChange, ConfigCommandKind, ConfigCommandPayload, ConfigCommandReport},
    transfer::{ConfigBackup, read_import_items},
    values::{
        NormalizedImportItem, load_config_views, normalize_entries, resolve_validate_entries,
        resolve_value_entry, system_config_to_view,
    },
};
use crate::cli::common::database::DatabaseAccess;
use crate::cli::common::{
    context::CliContext, database::connect_existing_database, error::CliResult,
};
use crate::config::definitions::{CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS};
use crate::db::repository::config_repo;
use crate::errors::{AsterError, Result};
use crate::services::ops::config::SystemConfig;
use aster_forge_config::system::{
    ConfigSensitivity, ConfigSource, SystemConfigEntry, SystemConfigStore, SystemConfigStoreConfig,
    SystemConfigStoreError,
};
use aster_forge_db::schema::{ForgeStore, SchemaPreflight};
use aster_forge_db::transaction::{self, TransactionEffects, TransactionOutcome};
use aster_forge_utils::id::RuntimeId;

/// Executes a runtime configuration subcommand against the target database.
pub async fn execute_config_command(
    context: &CliContext,
    command: &ConfigCommand,
) -> CliResult<ConfigCommandReport> {
    let config_sync = if command.writes_state() {
        Some(build_cli_config_sync_runtime(&context.config)?)
    } else {
        None
    };
    execute_config_command_with_runtime(&context.database, command, config_sync.as_ref()).await
}

async fn execute_config_command_with_runtime(
    database: &crate::config::DatabaseConfig,
    command: &ConfigCommand,
    config_sync: Option<&aster_forge_config::system::ConfigSyncRuntime>,
) -> CliResult<ConfigCommandReport> {
    let access = if command.writes_state() {
        DatabaseAccess::ReadWrite
    } else {
        DatabaseAccess::ReadOnly
    };
    let db = connect_existing_database(database, access).await?;
    let store = cli_system_config_store(&db).await?;

    match command {
        ConfigCommand::List => Ok(ConfigCommandReport::list(
            ConfigCommandKind::List,
            load_config_views(&store).await?,
        )),
        ConfigCommand::Export(args) => Ok(ConfigCommandReport {
            kind: ConfigCommandKind::Export,
            payload: ConfigCommandPayload::Backup(ConfigBackup::from_models(
                config_repo::find_all(&store).await?,
                args.include_sensitive,
            )?),
            changes: Vec::new(),
        }),
        ConfigCommand::Get(args) => {
            let key = args.required()?;
            let config = config_repo::find_by_key(&store, &key)
                .await?
                .map(system_config_to_view)
                .ok_or_else(|| AsterError::record_not_found(format!("config key '{key}'")))?;
            Ok(ConfigCommandReport::config(ConfigCommandKind::Get, config))
        }
        ConfigCommand::Set(args) => {
            let current = config_repo::find_all(&store).await?;
            let key = match args.key.resolve()? {
                Some(key) => key,
                None => interaction::select_key(&current)?,
            };
            let Some(entry) = resolve_value_entry(&key, &args.input, &current)? else {
                return Ok(ConfigCommandReport::config(
                    ConfigCommandKind::Unchanged,
                    interaction::unchanged_view(&key, &current)?,
                ));
            };
            let current = config_repo::find_all(&store).await?;
            let normalized = normalize_entries(&current, std::slice::from_ref(&entry))?;
            let normalized_item = normalized.into_iter().next().ok_or_else(|| {
                AsterError::internal_error("single config entry normalization returned no item")
            })?;
            let action = if current.iter().any(|item| item.key == normalized_item.key) {
                "would_update"
            } else {
                "would_add"
            };
            let preview = ConfigCommandReport::preview_config(normalized_item.preview(), action);
            if args.dry_run {
                return Ok(preview);
            }
            interaction::confirm_preview(&preview, "Apply this configuration update?", args.yes)?;
            let config_sync = required_cli_config_sync(config_sync)?;
            let mut reload = None;
            let saved = transaction::with_transaction_effects(
                &db,
                CliConfigReload::new(config_sync, &mut reload),
                async |txn, effects| {
                    let current = config_repo::find_all_in(&store, txn).await?;
                    let normalized = normalize_entries(&current, std::slice::from_ref(&entry))?;
                    let normalized_item = normalized.into_iter().next().ok_or_else(|| {
                        AsterError::internal_error(
                            "single config entry normalization returned no item",
                        )
                    })?;
                    let saved = save_item(&store, txn, &normalized_item).await?;
                    effects.keys.push(saved.key.clone());
                    Ok::<_, AsterError>(saved)
                },
            )
            .await?;
            reload.unwrap_or(Ok(()))?;
            Ok(ConfigCommandReport::config(
                ConfigCommandKind::Set,
                system_config_to_view(saved),
            ))
        }
        ConfigCommand::Delete(args) => {
            let key = args.key.required()?;
            let existing = config_repo::find_by_key(&store, &key)
                .await?
                .ok_or_else(|| AsterError::record_not_found(format!("config key '{key}'")))?;
            if existing.source == ConfigSource::System {
                return Err(
                    AsterError::from(SystemConfigStoreError::SystemKeyDeletionForbidden {
                        key: key.clone(),
                    })
                    .into(),
                );
            }
            let preview = ConfigCommandReport::preview_delete(key.clone());
            if args.dry_run {
                return Ok(preview);
            }
            interaction::confirm_preview(
                &preview,
                "Delete this custom configuration key?",
                args.yes,
            )?;
            let config_sync = required_cli_config_sync(config_sync)?;
            config_repo::delete_by_key(&store, &db, &key).await?;
            publish_cli_config_reload(config_sync, [key.clone()]).await?;
            Ok(ConfigCommandReport::delete(key))
        }
        ConfigCommand::Validate(args) => {
            let current = config_repo::find_all(&store).await?;
            let entries = resolve_validate_entries(args, &current)?;
            let normalized = normalize_entries(&current, &entries)?;
            let previews: Vec<SystemConfig> = normalized
                .iter()
                .map(NormalizedImportItem::preview)
                .collect();
            Ok(ConfigCommandReport::list(
                ConfigCommandKind::Validate,
                previews,
            ))
        }
        ConfigCommand::Import(args) => {
            let entries = read_import_items(&args.input_file)?;
            let current = config_repo::find_all(&store).await?;
            let normalized = normalize_entries(&current, &entries)?;
            {
                let changes = normalized
                    .iter()
                    .map(|item| ConfigChange {
                        action: if current.iter().any(|saved| saved.key == item.key) {
                            "would_update"
                        } else {
                            "would_add"
                        },
                        key: item.key.clone(),
                    })
                    .collect();
                let previews = normalized
                    .iter()
                    .map(NormalizedImportItem::preview)
                    .collect();
                let preview = ConfigCommandReport::preview_list(previews, changes);
                if args.dry_run {
                    return Ok(preview);
                }
                interaction::confirm_preview(
                    &preview,
                    "Import these configuration entries?",
                    args.yes,
                )?;
            }
            let config_sync = required_cli_config_sync(config_sync)?;
            let mut reload = None;
            let saved = transaction::with_transaction_effects(
                &db,
                CliConfigReload::new(config_sync, &mut reload),
                async |txn, effects| {
                    let current = config_repo::find_all_in(&store, txn).await?;
                    let normalized = normalize_entries(&current, &entries)?;
                    let mut saved = Vec::with_capacity(normalized.len());
                    for item in normalized {
                        let model = save_item(&store, txn, &item).await?;
                        effects.keys.push(model.key.clone());
                        saved.push(system_config_to_view(model));
                    }
                    Ok::<_, AsterError>(saved)
                },
            )
            .await?;
            reload.unwrap_or(Ok(()))?;
            Ok(ConfigCommandReport::list(ConfigCommandKind::Import, saved))
        }
    }
}

fn required_cli_config_sync(
    runtime: Option<&aster_forge_config::system::ConfigSyncRuntime>,
) -> Result<&aster_forge_config::system::ConfigSyncRuntime> {
    runtime.ok_or_else(|| AsterError::internal_error("config sync runtime is missing"))
}

async fn cli_system_config_store(db: &sea_orm::DatabaseConnection) -> Result<SystemConfigStore> {
    let ready = SchemaPreflight::new(db, aster_drive_migration::system_clock())
        .require::<SystemConfigStore>()
        .run()
        .await
        .map_err(|error| {
            AsterError::config_error(format!("system config schema check failed: {error}"))
        })?;
    SystemConfigStore::connect(
        &ready,
        SystemConfigStoreConfig::new(&CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS),
    )
    .map_err(|error| AsterError::config_error(format!("system config store unavailable: {error}")))
}

async fn save_item(
    store: &SystemConfigStore,
    txn: &sea_orm::DatabaseTransaction,
    item: &NormalizedImportItem,
) -> Result<SystemConfigEntry> {
    if let Some(existing) = config_repo::find_by_key_in(store, txn, &item.key).await?
        && existing.is_sensitive
        && !item.is_sensitive
    {
        return Err(AsterError::validation_error(
            "cannot remove sensitivity from an existing configuration",
        ));
    }
    let sensitivity = CONFIG_REGISTRY
        .get(&item.key)
        .is_none()
        .then_some(if item.is_sensitive {
            ConfigSensitivity::Sensitive
        } else {
            ConfigSensitivity::NotSensitive
        });
    config_repo::upsert_in(
        store,
        txn,
        &item.key,
        &item.value,
        Some(item.visibility),
        sensitivity,
        None,
    )
    .await
    .map_err(|error| {
        if item.is_sensitive {
            AsterError::database_operation(
                "failed to write sensitive configuration (values redacted)",
            )
        } else {
            error
        }
    })
}

fn build_cli_config_sync_runtime(
    config: &crate::config::Config,
) -> Result<aster_forge_config::system::ConfigSyncRuntime> {
    aster_forge_config::system::build_config_sync_runtime(
        &config.config_sync,
        crate::services::ops::config::runtime::CONFIG_RELOAD_NAMESPACE,
        RuntimeId::generate(),
    )
    .map_err(crate::services::ops::config::runtime::map_config_core_error)
}

/// Publishes the reload notification for the keys a CLI transaction saved.
///
/// It runs when the commit succeeded or its outcome is unknown, so a saved
/// value whose acknowledgement was lost still reaches running instances. The
/// publish result is handed back through `result` because the CLI reports a
/// failed notification as an error after the configuration was saved.
struct CliConfigReload<'a> {
    config_sync: &'a aster_forge_config::system::ConfigSyncRuntime,
    keys: Vec<String>,
    result: &'a mut Option<Result<()>>,
}

impl<'a> CliConfigReload<'a> {
    fn new(
        config_sync: &'a aster_forge_config::system::ConfigSyncRuntime,
        result: &'a mut Option<Result<()>>,
    ) -> Self {
        Self {
            config_sync,
            keys: Vec::new(),
            result,
        }
    }
}

impl TransactionEffects for CliConfigReload<'_> {
    async fn finish(self, outcome: TransactionOutcome) {
        if outcome.may_have_committed() {
            *self.result = Some(publish_cli_config_reload(self.config_sync, self.keys).await);
        }
    }
}

async fn publish_cli_config_reload(
    runtime: &aster_forge_config::system::ConfigSyncRuntime,
    keys: impl IntoIterator<Item = impl Into<String>>,
) -> Result<()> {
    let keys = keys.into_iter().map(Into::into).collect::<Vec<_>>();
    if keys.is_empty() {
        return Ok(());
    }
    runtime
        .publish_reload(keys)
        .await
        .map_err(|_| AsterError::config_error(
            "configuration was saved, but reload notification failed; check config_sync or restart the affected instances"))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
