//! 仓储模块：`config_repo`；基于 Forge `SystemConfigStore` 的系统配置读写适配。

use aster_drive_model::types::MediaProcessorKind;
use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_config::system::{
    ConfigAudience, ConfigRegistry, ConfigSensitivity, ConfigVisibility, StorageValue,
    SystemConfigEntry, SystemConfigStore, SystemConfigUpsert, ValueRewrite,
};
use sea_orm::DatabaseConnection;

use crate::config::bool_like::parse_bool_like;
use crate::config::definitions::Product;
use crate::config::definitions::{CONFIG_REGISTRY, MEDIA_PROCESSING_REGISTRY_JSON_KEY};
use crate::config::media_processing;
use crate::config::preview_apps as apps;
use crate::errors::{AsterError, Result};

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

fn audit_store_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    AsterError::validation_error(error.to_string())
}

/// Lists every system configuration row through the registry-backed store.
pub async fn find_all(store: &SystemConfigStore) -> Result<Vec<SystemConfigEntry>> {
    Ok(store.list_all().await?)
}

/// Lists every system configuration row inside the caller's transaction.
pub async fn find_all_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
) -> Result<Vec<SystemConfigEntry>> {
    Ok(store.list_all_in(txn).await?)
}

/// Returns one keyset page of configuration rows ordered by id with the total row count.
pub async fn find_paginated(
    store: &SystemConfigStore,
    limit: PageLimit,
    after_id: Option<i64>,
) -> Result<CursorPage<SystemConfigEntry, IdCursor>> {
    let cursor = after_id.map(|id| IdCursor { id });
    Ok(store.list_page(limit, cursor.as_ref()).await?)
}

/// Loads one configuration row by key. Returns `None` when the key is unknown.
pub async fn find_by_key(
    store: &SystemConfigStore,
    key: &str,
) -> Result<Option<SystemConfigEntry>> {
    Ok(store.find(key).await?)
}

/// Loads one configuration row by key inside the caller's transaction.
pub async fn find_by_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<Option<SystemConfigEntry>> {
    Ok(store.find_in(txn, key).await?)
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
    Ok(store.list_visible_custom(audience).await?)
}

/// Serializes configuration mutations by locking the row for `key` inside the caller's
/// transaction.
pub async fn lock_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<SystemConfigEntry> {
    Ok(store
        .lock_key_in(txn, key)
        .await
        .map(|locked| (*locked).clone())?)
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
    Ok(store
        .upsert(SystemConfigUpsert {
            value,
            visibility,
            sensitivity,
            updated_by,
        })
        .await?)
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
        store.list_all_in(txn).await?,
    );
    let value = normalized_storage_value(&CONFIG_REGISTRY, &lookup, key, value)?;
    Ok(store
        .upsert_in(
            txn,
            SystemConfigUpsert {
                value,
                visibility,
                sensitivity,
                updated_by,
            },
        )
        .await?)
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
    Ok(store
        .upsert(SystemConfigUpsert {
            value: storage,
            visibility,
            sensitivity,
            updated_by,
        })
        .await?)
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
        store.list_all_in(txn).await?,
    );
    let storage = CONFIG_REGISTRY
        .value_to_storage_for_key(&lookup, key, value)
        .map_err(audit_store_error)?;
    Ok(store
        .upsert_in(
            txn,
            SystemConfigUpsert {
                value: storage,
                visibility,
                sensitivity,
                updated_by,
            },
        )
        .await?)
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
        store
            .delete_custom_in(txn, key)
            .await
            .map_err(AsterError::from)
    })
    .await
}

/// Deletes a custom configuration key inside the caller's transaction.
pub async fn delete_by_key_in(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
    key: &str,
) -> Result<()> {
    store
        .delete_custom_in(txn, key)
        .await
        .map_err(AsterError::from)
}

/// Inserts a system configuration value only when the key has no row yet;
/// returns `true` when this call created it, `false` when a value already
/// existed (never overwritten).
pub async fn ensure_system_value_if_missing(
    store: &SystemConfigStore,
    key: &str,
    value: &str,
) -> Result<bool> {
    let seeded = store.ensure_system_value_if_missing(key, value).await?;
    Ok(seeded == aster_forge_config::system::Seeded::Inserted)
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
    let media_inserted = store
        .ensure_system_value_if_missing(
            MEDIA_PROCESSING_REGISTRY_JSON_KEY,
            &bootstrap_media_processing_registry_default_value(get_env),
        )
        .await?
        == aster_forge_config::system::Seeded::Inserted;
    let report = store.ensure_defaults().await?;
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

    Ok(report.inserted.saturating_add(usize::from(media_inserted)))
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
            .map_err(AsterError::from)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_migration::{MigrationContext, Migrator, system_clock};
    use aster_forge_config::system::{
        SystemConfigStore, SystemConfigStoreConfig, SystemConfigStoreError,
    };
    use aster_forge_db::schema::ForgeStore;
    use sea_orm::{ConnectionTrait, Database, DatabaseBackend, Statement};

    async fn test_store() -> (DatabaseConnection, SystemConfigStore) {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("config repository test db should connect");
        let ready = Migrator::run(&db, MigrationContext::without_master_key(system_clock()))
            .await
            .expect("config repository test migrations should run");
        let store = SystemConfigStore::connect(
            &ready,
            SystemConfigStoreConfig::new(
                &CONFIG_REGISTRY,
                crate::config::definitions::DEPRECATED_SYSTEM_CONFIG_KEYS,
            ),
        )
        .expect("system config store should connect");
        (db, store)
    }

    #[test]
    fn structured_store_errors_map_without_message_parsing() {
        let not_found = AsterError::from(SystemConfigStoreError::KeyNotFound {
            key: "config.'\"\\漢字🔑".to_string(),
        });
        assert_eq!(not_found.code(), "E006");
        assert_eq!(not_found.message(), "config key 'config.'\"\\漢字🔑'");

        let forbidden = AsterError::from(SystemConfigStoreError::SystemKeyDeletionForbidden {
            key: "webdav_enabled".to_string(),
        });
        assert_eq!(forbidden.code(), "E013");
        assert_eq!(forbidden.message(), "cannot delete system configuration");

        let unregistered = AsterError::from(SystemConfigStoreError::UnregisteredSystemKey {
            key: "missing".to_string(),
        });
        assert_eq!(unregistered.code(), "E004");
    }

    #[tokio::test]
    async fn missing_key_reports_not_found_with_the_exact_key() {
        let (db, store) = test_store().await;
        for key in ["missing.'\"\\漢字🔑", "custom.spaced key"] {
            let error = delete_by_key(&store, &db, key).await.unwrap_err();
            assert_eq!(error.code(), "E006");
            assert_eq!(error.http_status(), actix_web::http::StatusCode::NOT_FOUND);
            assert_eq!(error.message(), format!("config key '{key}'"));
        }
    }

    #[tokio::test]
    async fn deleting_a_system_key_is_forbidden_and_unregistered_keys_are_internal() {
        let (db, store) = test_store().await;
        ensure_system_value_if_missing(&store, "webdav_enabled", "false")
            .await
            .unwrap();
        let forbidden = delete_by_key(&store, &db, "webdav_enabled")
            .await
            .unwrap_err();
        assert_eq!(forbidden.code(), "E013");
        assert_eq!(
            forbidden.http_status(),
            actix_web::http::StatusCode::FORBIDDEN
        );
        assert_eq!(forbidden.message(), "cannot delete system configuration");

        let key = "unregistered.'漢";
        let unregistered = ensure_system_value_if_missing(&store, key, "true")
            .await
            .unwrap_err();
        assert_eq!(unregistered.code(), "E004");
        assert_eq!(
            unregistered.http_status(),
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(unregistered.message().contains(key));
    }

    #[tokio::test]
    async fn unrelated_database_failure_stays_an_internal_error() {
        let (db, store) = test_store().await;
        db.execute_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DROP TABLE aster_forge_system_config",
        ))
        .await
        .expect("fixture table should drop");
        let error = delete_by_key(&store, &db, "custom.key").await.unwrap_err();
        assert_eq!(error.code(), "E002");
        assert_eq!(
            error.http_status(),
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
        );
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
