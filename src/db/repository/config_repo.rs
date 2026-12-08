//! 仓储模块：`config_repo`。
//!
//! AsterDrive's seeding on top of Forge's [`SystemConfigStore`]: the registry defaults, the
//! bootstrap media processors chosen through the environment, and the normalization of legacy
//! stored values. Every other read and write goes to the store directly.

use crate::config::bool_like::parse_bool_like;
use crate::config::definitions::MEDIA_PROCESSING_REGISTRY_JSON_KEY;
use crate::config::media_processing;
use crate::errors::Result;
use crate::services::preview::apps;
use aster_drive_model::types::MediaProcessorKind;
use aster_forge_config::{Seeded, SystemConfigEntry, SystemConfigStore, SystemConfigStoreError};
use aster_forge_db::transaction::InTransaction;
use sea_orm::DatabaseConnection;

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

/// 确保所有系统配置存在，同步元信息（不覆盖用户修改的 value）
///
/// Seeds the media processing registry from the bootstrap environment flags first (only when the
/// key is missing), then the registry defaults (which also delete deprecated keys), then rewrites
/// legacy stored values of product keys in place. `db` is the writer the store uses; the
/// rewrites run in their own transactions on it. Returns how many rows were inserted.
pub async fn ensure_defaults_with_env<F>(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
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
        == Seeded::Inserted;
    let report = store.ensure_defaults().await?;
    if !media_inserted {
        rewrite_product_config(
            db,
            store,
            MEDIA_PROCESSING_REGISTRY_JSON_KEY,
            normalize_existing_media_processing_registry_config_value,
        )
        .await?;
    }
    rewrite_product_config(
        db,
        store,
        crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
        normalize_existing_cors_allowed_origins_config_value,
    )
    .await?;
    rewrite_product_config(
        db,
        store,
        crate::config::preview_apps::PREVIEW_APPS_CONFIG_KEY,
        normalize_existing_preview_apps_config_value,
    )
    .await?;

    Ok(report.inserted + usize::from(media_inserted))
}

/// The row of `key` read under its lock in `txn`, or `None` when it does not exist. The witness
/// proves the lock for clock reads after it (`Clock::now`). Reads inside
/// a writer transaction go through the transaction: the store's own pool is the writer, which the
/// transaction holds on SQLite.
pub async fn find_locked_in<'t>(
    store: &SystemConfigStore,
    txn: &'t impl InTransaction,
    key: &str,
) -> Result<Option<aster_forge_db::lock::Locked<'t, SystemConfigEntry>>> {
    match store.lock_key_in(txn, key).await {
        Ok(entry) => Ok(Some(entry)),
        Err(SystemConfigStoreError::KeyNotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Rewrites the stored value of `key` when `normalize` returns a new one, keeping its
/// `updated_at` and `updated_by`. A missing key is left alone.
async fn rewrite_product_config(
    db: &DatabaseConnection,
    store: &SystemConfigStore,
    key: &str,
    normalize: fn(&str) -> Option<String>,
) -> Result<()> {
    let txn = aster_forge_db::transaction::begin(db).await?;
    store.rewrite_value_in(&txn, key, normalize).await?;
    aster_forge_db::transaction::commit(txn).await?;
    Ok(())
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

fn normalize_existing_cors_allowed_origins_config_value(existing: &str) -> Option<String> {
    match crate::config::cors::normalize_existing_allowed_origins_config_value(existing) {
        Ok(normalized) => Some(normalized),
        Err(error) => {
            tracing::warn!(
                error = %error,
                key = crate::config::cors::CORS_ALLOWED_ORIGINS_KEY,
                "failed to migrate legacy CORS origins; clearing invalid whitelist"
            );
            Some("[]".to_string())
        }
    }
}

fn normalize_existing_media_processing_registry_config_value(existing: &str) -> Option<String> {
    match media_processing::normalize_existing_media_processing_registry_config_value(existing) {
        Ok(normalized) => Some(normalized),
        Err(error) => {
            tracing::warn!(
                error = %error,
                key = MEDIA_PROCESSING_REGISTRY_JSON_KEY,
                "failed to normalize existing media processing registry during default config sync"
            );
            None
        }
    }
}

fn normalize_existing_preview_apps_config_value(existing: &str) -> Option<String> {
    match apps::public_preview_apps_config_has_missing_required_builtins(existing) {
        Ok(false) => None,
        Ok(true) => match apps::normalize_public_preview_apps_config_value(existing) {
            Ok(normalized) => Some(normalized),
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
    }
}

#[cfg(test)]
mod tests;
