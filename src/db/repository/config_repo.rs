//! 仓储模块：`config_repo`；基于 Forge `SystemConfigStore` 的系统配置读写适配。

use aster_drive_model::types::MediaProcessorKind;
use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_config::system::{
    ConfigAudience, ConfigRegistry, ConfigSensitivity, ConfigVisibility, StorageValue,
    SystemConfigEntry, SystemConfigStore, SystemConfigStoreError, SystemConfigUpsert, ValueRewrite,
};
use sea_orm::DatabaseConnection;

use crate::config::bool_like::parse_bool_like;
use crate::config::definitions::Product;
use crate::config::definitions::{CONFIG_REGISTRY, MEDIA_PROCESSING_REGISTRY_JSON_KEY};
use crate::config::media_processing;
use crate::errors::{AsterError, Result};
use crate::services::preview::apps;

const BOOTSTRAP_ENABLE_VIPS_CLI_ENV: &str = "ASTER_BOOTSTRAP_ENABLE_VIPS_CLI";
const BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV: &str = "ASTER_BOOTSTRAP_ENABLE_FFMPEG_CLI";
const BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV: &str = "ASTER_BOOTSTRAP_ENABLE_FFPROBE_CLI";
const BOOTSTRAP_MEDIA_PROCESSOR_ENV_FLAGS: &[(MediaProcessorKind, &str)] = &[
    (MediaProcessorKind::VipsCli, BOOTSTRAP_ENABLE_VIPS_CLI_ENV),
    (
        MediaProcessorKind::FfmpegCli,
        BOOTSTRAP_ENABLE_FFMPEG_CLI_ENV,
    ),
    (
        MediaProcessorKind::FfprobeCli,
        BOOTSTRAP_ENABLE_FFPROBE_CLI_ENV,
    ),
];

/// Maps a structured Forge config-store error onto AsterDrive's error model.
fn map_store_error(error: SystemConfigStoreError) -> AsterError {
    match error {
        SystemConfigStoreError::KeyNotFound { key } => {
            AsterError::record_not_found(format!("config key '{key}'"))
        }
        SystemConfigStoreError::SystemKeyDeletionForbidden { .. } => {
            AsterError::auth_forbidden("cannot delete system configuration")
        }
        SystemConfigStoreError::UnregisteredSystemKey { key } => AsterError::internal_error(
            format!("config key '{key}' is not registered in the system configuration registry"),
        ),
        SystemConfigStoreError::ForeignCheckedValue { key } => AsterError::internal_error(format!(
            "config key '{key}' was checked by another configuration registry"
        )),
        SystemConfigStoreError::RegisteredKeyAsCustom { key } => AsterError::validation_error(
            format!("config key '{key}' is registered and cannot be written as a custom key"),
        ),
        SystemConfigStoreError::SensitivityOnSystemKey { key } => AsterError::validation_error(
            format!("the sensitivity of system config '{key}' comes from the registry"),
        ),
        SystemConfigStoreError::SensitivityRemoval { .. } => {
            AsterError::validation_error("cannot remove sensitivity from an existing configuration")
        }
        SystemConfigStoreError::ValueTooLarge { key, max_bytes } => AsterError::validation_error(
            format!("config key '{key}' exceeds the maximum value size of {max_bytes} bytes"),
        ),
        SystemConfigStoreError::InvalidRegistry(source) => AsterError::internal_error(format!(
            "the system configuration registry defaults are invalid: {source}"
        )),
        SystemConfigStoreError::RefusedValue(source) => {
            AsterError::validation_error(source.to_string())
        }
        SystemConfigStoreError::Clock(problem) => AsterError::internal_error(format!(
            "the system clock is outside the range configuration rows can store: {problem}"
        )),
        SystemConfigStoreError::AfterInsert(problem) => AsterError::internal_error(format!(
            "setting the configuration row timestamp failed: {problem}"
        )),
        SystemConfigStoreError::Database(error) => AsterError::from(error),
    }
}

fn map_store_result<T>(result: std::result::Result<T, SystemConfigStoreError>) -> Result<T> {
    result.map_err(map_store_error)
}

fn audit_store_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    AsterError::validation_error(error.to_string())
}

/// Public wrapper around the store-error mapping for services that only hold the store.
pub fn map_public_store_error(error: SystemConfigStoreError) -> AsterError {
    map_store_error(error)
}

/// Lists every system configuration row through the registry-backed store.
pub async fn find_all(store: &SystemConfigStore) -> Result<Vec<SystemConfigEntry>> {
    map_store_result(store.list_all().await)
}

/// Lists every system configuration row inside the caller's transaction.
pub async fn find_all_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
) -> Result<Vec<SystemConfigEntry>> {
    map_store_result(store.list_all_in(txn).await)
}

/// Returns one keyset page of configuration rows ordered by id with the total row count.
pub async fn find_paginated(
    store: &SystemConfigStore,
    limit: PageLimit,
    after_id: Option<i64>,
) -> Result<CursorPage<SystemConfigEntry, IdCursor>> {
    let cursor = after_id.map(|id| IdCursor { id });
    map_store_result(store.list_page(limit, cursor.as_ref()).await)
}

/// Loads one configuration row by key. Returns `None` when the key is unknown.
pub async fn find_by_key(
    store: &SystemConfigStore,
    key: &str,
) -> Result<Option<SystemConfigEntry>> {
    map_store_result(store.find(key).await)
}

/// Loads one configuration row by key inside the caller's transaction.
pub async fn find_by_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<Option<SystemConfigEntry>> {
    map_store_result(store.find_in(txn, key).await)
}

/// Lists custom (non-system) configuration rows whose visibility allows reads for `audience`.
pub async fn find_visible_custom(
    store: &SystemConfigStore,
    include_authenticated: bool,
) -> Result<Vec<SystemConfigEntry>> {
    let audience = if include_authenticated {
        ConfigAudience::Authenticated
    } else {
        ConfigAudience::Public
    };
    map_store_result(store.list_visible_custom(audience).await)
}

/// Serializes configuration mutations by locking the row for `key` inside the caller's
/// transaction.
pub async fn lock_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<SystemConfigEntry> {
    map_store_result(
        store
            .lock_key_in(txn, key)
            .await
            .map(|locked| (*locked).clone()),
    )
}

/// Serializes configuration mutations by taking a row lock on the given key inside the caller's
/// transaction. Fails when the key's row does not exist.
pub async fn lock_by_key(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<()> {
    lock_key_in(store, txn, key).await.map(|_| ())
}

/// Writes a configuration value attributed to an authenticated actor, leaving visibility
/// unchanged.
pub async fn upsert(
    store: &SystemConfigStore,
    key: &str,
    value: &str,
    updated_by: i64,
) -> Result<SystemConfigEntry> {
    upsert_with_actor(store, key, value, Some(updated_by)).await
}

/// Writes a configuration value with an optional actor attribution (system
/// bootstrap writes use `None`), leaving visibility unchanged.
pub async fn upsert_with_actor(
    store: &SystemConfigStore,
    key: &str,
    value: &str,
    updated_by: Option<i64>,
) -> Result<SystemConfigEntry> {
    upsert_with_options(store, key, value, None, None, updated_by).await
}

/// Writes a configuration value, optionally overriding a custom key's visibility and sensitivity.
pub async fn upsert_with_options(
    store: &SystemConfigStore,
    key: &str,
    value: &str,
    visibility: Option<ConfigVisibility>,
    sensitivity: Option<ConfigSensitivity>,
    updated_by: Option<i64>,
) -> Result<SystemConfigEntry> {
    let lookup = aster_forge_config::system::SyncConfigSnapshot::<Product>::from_configs(
        find_all(store).await?,
    );
    let value = normalized_storage_value(&CONFIG_REGISTRY, &lookup, key, value)?;
    map_store_result(
        store
            .upsert(SystemConfigUpsert {
                value,
                visibility,
                sensitivity,
                updated_by,
            })
            .await,
    )
}

/// Writes a configuration value inside the caller's transaction.
pub async fn upsert_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
    value: &str,
    visibility: Option<ConfigVisibility>,
    sensitivity: Option<ConfigSensitivity>,
    updated_by: Option<i64>,
) -> Result<SystemConfigEntry> {
    let lookup = aster_forge_config::system::SyncConfigSnapshot::<Product>::from_configs(
        map_store_result(store.list_all_in(txn).await)?,
    );
    let value = normalized_storage_value(&CONFIG_REGISTRY, &lookup, key, value)?;
    map_store_result(
        store
            .upsert_in(
                txn,
                SystemConfigUpsert {
                    value,
                    visibility,
                    sensitivity,
                    updated_by,
                },
            )
            .await,
    )
}

/// Writes an API-facing config value, converting it through the registry first.
pub async fn upsert_value(
    store: &SystemConfigStore,
    key: &str,
    value: &aster_forge_config::system::ConfigValue,
    visibility: Option<ConfigVisibility>,
    sensitivity: Option<ConfigSensitivity>,
    updated_by: Option<i64>,
) -> Result<SystemConfigEntry> {
    let lookup = aster_forge_config::system::SyncConfigSnapshot::<Product>::from_configs(
        find_all(store).await?,
    );
    let storage = CONFIG_REGISTRY
        .value_to_storage_for_key(&lookup, key, value)
        .map_err(audit_store_error)?;
    map_store_result(
        store
            .upsert(SystemConfigUpsert {
                value: storage,
                visibility,
                sensitivity,
                updated_by,
            })
            .await,
    )
}

/// Writes an API-facing config value inside the caller's transaction.
pub async fn upsert_value_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
    value: &aster_forge_config::system::ConfigValue,
    visibility: Option<ConfigVisibility>,
    sensitivity: Option<ConfigSensitivity>,
    updated_by: Option<i64>,
) -> Result<SystemConfigEntry> {
    let lookup = aster_forge_config::system::SyncConfigSnapshot::<Product>::from_configs(
        map_store_result(store.list_all_in(txn).await)?,
    );
    let storage = CONFIG_REGISTRY
        .value_to_storage_for_key(&lookup, key, value)
        .map_err(audit_store_error)?;
    map_store_result(
        store
            .upsert_in(
                txn,
                SystemConfigUpsert {
                    value: storage,
                    visibility,
                    sensitivity,
                    updated_by,
                },
            )
            .await,
    )
}

fn normalized_storage_value(
    registry: &ConfigRegistry<Product>,
    lookup: &dyn aster_forge_config::system::ConfigValueLookup<Product>,
    key: &str,
    value: &str,
) -> Result<StorageValue> {
    registry
        .storage_value(lookup, key, value)
        .map_err(audit_store_error)
}

/// Deletes a custom configuration key; system configuration keys are rejected
/// as forbidden, unknown keys as not-found.
pub async fn delete_by_key(
    store: &SystemConfigStore,
    db: &DatabaseConnection,
    key: &str,
) -> Result<()> {
    aster_forge_db::transaction::with_transaction(db, async |txn| {
        map_store_result(store.delete_custom_in(txn, key).await)
    })
    .await
}

/// Deletes a custom configuration key inside the caller's transaction.
pub async fn delete_by_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<()> {
    map_store_result(store.delete_custom_in(txn, key).await)
}

/// Inserts a system configuration value only when the key has no row yet;
/// returns `true` when this call created it, `false` when a value already
/// existed (never overwritten).
pub async fn ensure_system_value_if_missing(
    store: &SystemConfigStore,
    key: &str,
    value: &str,
) -> Result<bool> {
    map_store_result(store.ensure_system_value_if_missing(key, value).await)
        .map(|seeded| seeded == aster_forge_config::system::Seeded::Inserted)
}

fn bootstrap_media_processing_registry_default_value<F>(get_env: &F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let enabled_processors = bootstrap_enabled_media_processors(get_env);

    if enabled_processors.is_empty() {
        return media_processing::default_media_processing_registry_json();
    }

    let mut config = media_processing::default_media_processing_registry();
    for processor in &mut config.processors {
        if enabled_processors.contains(&processor.kind) {
            processor.enabled = true;
        }
    }

    serde_json::to_string_pretty(&config).unwrap_or_else(|error| {
        tracing::warn!(%error, "failed to serialize bootstrapped media processing registry");
        media_processing::default_media_processing_registry_json()
    })
}

fn bootstrap_enabled_media_processors<F>(get_env: &F) -> Vec<MediaProcessorKind>
where
    F: Fn(&str) -> Option<String>,
{
    BOOTSTRAP_MEDIA_PROCESSOR_ENV_FLAGS
        .iter()
        .filter_map(|(kind, env_name)| env_flag_enabled(get_env, env_name).then_some(*kind))
        .collect()
}

fn env_flag_enabled<F>(get_env: &F, name: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let value = get_env(name);
    match value.as_deref() {
        Some(raw) => match parse_bool_like(raw) {
            Some(parsed) => parsed,
            None => {
                tracing::warn!("invalid boolean for {}: {}", name, raw);
                false
            }
        },
        None => false,
    }
}

/// 确保所有系统配置存在，同步元信息（不覆盖用户修改的 value）
pub async fn ensure_defaults_with_env<F>(
    store: &SystemConfigStore,
    db: &DatabaseConnection,
    get_env: &F,
) -> Result<usize>
where
    F: Fn(&str) -> Option<String>,
{
    ensure_defaults_inner(store, db, get_env).await
}

async fn ensure_defaults_inner<F>(
    store: &SystemConfigStore,
    db: &DatabaseConnection,
    get_env: &F,
) -> Result<usize>
where
    F: Fn(&str) -> Option<String>,
{
    let media_inserted = map_store_result(
        store
            .ensure_system_value_if_missing(
                MEDIA_PROCESSING_REGISTRY_JSON_KEY,
                &bootstrap_media_processing_registry_default_value(get_env),
            )
            .await,
    )? == aster_forge_config::system::Seeded::Inserted;
    let report = map_store_result(store.ensure_defaults().await)?;
    if !media_inserted {
        rewrite_registered_value(store, db, MEDIA_PROCESSING_REGISTRY_JSON_KEY, |existing| {
            match media_processing::normalize_existing_media_processing_registry_config_value(
                existing,
            ) {
                Ok(normalized) if normalized != existing => Some(normalized),
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        key = MEDIA_PROCESSING_REGISTRY_JSON_KEY,
                        "failed to normalize existing media processing registry during default config sync"
                    );
                    None
                }
            }
        })
        .await?;
    }
    rewrite_registered_value(
        store,
        db,
        crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
        |existing| match crate::config::cors::normalize_existing_allowed_origins_config_value(
            existing,
        ) {
            Ok(normalized) if normalized != existing => Some(normalized),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    key = crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
                    "failed to migrate legacy CORS origins; clearing invalid whitelist"
                );
                Some("[]".to_string())
            }
        },
    )
    .await?;
    rewrite_registered_value(
        store,
        db,
        crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY,
        |existing| match apps::public_preview_apps_config_has_missing_required_builtins(existing) {
            Ok(false) => None,
            Ok(true) => match apps::normalize_public_preview_apps_config_value(existing) {
                Ok(normalized) if normalized != existing => Some(normalized),
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        key = crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY,
                        "failed to normalize existing preview app registry during default config sync"
                    );
                    None
                }
            },
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    key = crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY,
                    "failed to normalize existing preview app registry during default config sync"
                );
                None
            }
        },
    )
    .await?;

    Ok(report.inserted + usize::from(media_inserted))
}

async fn rewrite_registered_value<F>(
    store: &SystemConfigStore,
    db: &DatabaseConnection,
    key: &str,
    rewrite: F,
) -> Result<ValueRewrite>
where
    F: Fn(&str) -> Option<String> + Send + Sync,
{
    let transaction_key = key.to_string();
    aster_forge_db::transaction::with_transaction(db, async |txn| {
        store
            .rewrite_value_in(txn, &transaction_key, |value| rewrite(value))
            .await
            .map_err(map_store_error)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_errors_map_to_stable_product_errors_without_message_parsing() {
        let not_found = map_store_error(SystemConfigStoreError::KeyNotFound {
            key: "unknown.key".to_string(),
        });
        assert_eq!(not_found.code(), "E006");
        assert!(not_found.message().contains("unknown.key"));

        let forbidden = map_store_error(SystemConfigStoreError::SystemKeyDeletionForbidden {
            key: "webdav_enabled".to_string(),
        });
        assert_eq!(forbidden.code(), "E013");
        assert!(
            forbidden
                .message()
                .contains("cannot delete system configuration")
        );

        let unregistered = map_store_error(SystemConfigStoreError::UnregisteredSystemKey {
            key: "missing".to_string(),
        });
        assert_eq!(unregistered.code(), "E004");
    }

    #[test]
    fn wrapped_message_parsing_is_gone() {
        let source = include_str!("config_repo.rs");
        let removed = ["config_key_", "from_message"].concat();
        assert!(!source.contains(&removed));
    }

    #[test]
    fn bootstrap_media_processing_registry_default_value_enables_env_flag_processors() {
        let default_value = bootstrap_media_processing_registry_default_value(&|_| None);
        assert_eq!(
            default_value,
            media_processing::default_media_processing_registry_json()
        );

        let enabled = bootstrap_media_processing_registry_default_value(&|name| {
            (name == BOOTSTRAP_ENABLE_VIPS_CLI_ENV).then(|| "1".to_string())
        });
        let config: media_processing::MediaProcessingRegistryConfig =
            serde_json::from_str(&enabled).expect("bootstrap registry JSON should parse");
        let vips =
            media_processing::processor_config_for_kind(&config, MediaProcessorKind::VipsCli)
                .expect("vips processor should exist");
        assert!(vips.enabled);
    }
}
