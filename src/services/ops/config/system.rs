//! 系统配置的管理端读写入口：upsert/delete、注册表元数据投影、登录方式与邮件
//! 依赖联动、公开缓存失效、reload 通知发布以及配置变更审计。

use crate::config::definitions::CONFIG_REGISTRY;
use crate::config::media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY;
use crate::config::operations::{MEDIA_METADATA_ENABLED_KEY, MEDIA_METADATA_MAX_SOURCE_BYTES_KEY};
use crate::config::{auth_runtime, mail};
use crate::db::repository::{auth_policy_repo, config_repo, external_auth_provider_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit::{self, AuditContext};
use aster_forge_api::OffsetPage;
use aster_forge_config::{ConfigSource, ConfigValueType, ConfigVisibility};
use aster_forge_config::{ConfigValue, config_value_audit_string};
use aster_forge_config::{SystemConfigEntry, SystemConfigStore, SystemConfigUpsert};
use aster_forge_db::transaction;
use aster_forge_db::transaction::InTransaction;
use aster_forge_external_auth::default_registry;
use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Admin-facing presentation of one stored system config entry.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct SystemConfig {
    /// Stored row ID.
    pub id: i64,
    /// Unique config key.
    pub key: String,
    /// Presented value; invalid stored values degrade to an empty presentation.
    pub value: ConfigValue,
    /// Storage/validation type of the value.
    pub value_type: ConfigValueType,
    /// Whether a change requires a process restart to take effect.
    pub requires_restart: bool,
    /// Whether the value is a credential that must be redacted in listings and audit logs.
    pub is_sensitive: bool,
    /// Where the current value came from, e.g. system default or admin edit.
    pub source: ConfigSource,
    /// Whether the entry is exposed through public (unauthenticated) endpoints.
    pub visibility: ConfigVisibility,
    /// Namespace grouping the entry; empty for built-in keys.
    pub namespace: String,
    /// Settings page category this entry is grouped under.
    pub category: String,
    /// Plain-text description from the registry definition.
    pub description: String,
    /// Timestamp of the last change.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// ID of the user who last changed the entry; `None` for seeded defaults.
    pub updated_by: Option<i64>,
}

impl From<SystemConfigEntry> for SystemConfig {
    fn from(model: SystemConfigEntry) -> Self {
        let mut presented = model.present(|error| {
            tracing::warn!(
                error = %error,
                "invalid stored config value; returning an empty presentation value"
            );
        });
        if presented.key == crate::config::audit::AUDIT_LOG_RECORDED_ACTIONS_KEY
            && let ConfigValue::StringArray(values) = &mut presented.value
        {
            values.retain(|value| {
                aster_drive_model::types::AuditAction::from_str_name(value)
                    .is_some_and(|action| !action.is_workspace_mutation())
            });
        }
        Self {
            id: presented.id,
            key: presented.key,
            value: presented.value,
            value_type: presented.value_type,
            requires_restart: presented.requires_restart,
            is_sensitive: presented.is_sensitive,
            source: presented.source,
            visibility: presented.visibility,
            namespace: presented.namespace,
            category: presented.category,
            description: presented.description,
            updated_at: presented.updated_at,
            updated_by: presented.updated_by,
        }
    }
}

/// Lists config entries ordered by key with registry definition metadata applied;
/// `limit` is clamped to 1..=100.
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    limit: u64,
    offset: u64,
) -> Result<OffsetPage<SystemConfig>> {
    let limit = limit.clamp(1, 100);
    // The table holds one row per registered or custom key, a bounded set, so the page is taken
    // from the full listing; the store pages by cursor only.
    let models = state.forge_stores().system_config.list_all().await?;
    let total = u64::try_from(models.len()).unwrap_or(u64::MAX);
    let items = models
        .into_iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|config| CONFIG_REGISTRY.apply_definition(config))
        .map(Into::into)
        .collect();
    Ok(OffsetPage::new(items, total, limit, offset))
}

/// Returns one config entry with registry definition metadata applied, or a
/// record-not-found error when the key is absent.
pub async fn get_by_key(state: &impl SharedRuntimeState, key: &str) -> Result<SystemConfig> {
    state
        .forge_stores()
        .system_config
        .find(key)
        .await?
        .map(|config| CONFIG_REGISTRY.apply_definition(config))
        .map(Into::into)
        .ok_or_else(|| AsterError::record_not_found(format!("config key '{key}'")))
}

/// Returns the runtime readiness status of the configured media processing CLI tools.
pub fn get_media_processing_runtime_status(
    state: &impl SharedRuntimeState,
) -> crate::config::media_processing::MediaProcessingRuntimeStatus {
    crate::config::media_processing::media_processing_runtime_status(state.runtime_config())
}

/// Upserts a config value with the entry's default visibility handling, applies
/// dependent config changes, invalidates dependent public caches, and publishes
/// a reload notification.
pub async fn set(
    state: &impl SharedRuntimeState,
    key: &str,
    value: impl Into<ConfigValue>,
    updated_by: i64,
) -> Result<SystemConfig> {
    set_with_visibility(state, key, value, None, updated_by).await
}

/// Same as [`set`], but additionally overrides the entry visibility; only custom
/// (non-registry) keys accept a visibility change.
pub async fn set_with_visibility(
    state: &impl SharedRuntimeState,
    key: &str,
    value: impl Into<ConfigValue>,
    visibility: Option<ConfigVisibility>,
    updated_by: i64,
) -> Result<SystemConfig> {
    validate_visibility_target(key, visibility)?;
    let value = value.into();
    let normalized_value = CONFIG_REGISTRY
        .value_to_storage_for_key(state.runtime_config().as_ref(), key, &value)
        .map_err(AsterError::from)?;

    let changed =
        upsert_config_and_apply_dependents(state, key, &normalized_value, visibility, updated_by)
            .await?;
    let config = changed
        .iter()
        .find(|item| item.key == key)
        .cloned()
        .ok_or_else(|| AsterError::internal_error(format!("saved config key '{key}' missing")))?;
    let changed_keys = changed
        .iter()
        .map(|changed_config| changed_config.key.clone())
        .collect::<Vec<_>>();
    for changed_config in &changed {
        invalidate_dependent_public_config_caches(&changed_config.key);
    }
    publish_config_reload(state, changed_keys.iter(), "upsert").await?;
    Ok(config.into())
}

/// Deletes the config entry, evicts it from the runtime config, invalidates
/// dependent public caches, and publishes a reload notification.
pub async fn delete(state: &impl SharedRuntimeState, key: &str) -> Result<()> {
    let result: Result<()> = async {
        let txn = transaction::begin(state.writer_db()).await?;
        state
            .forge_stores()
            .system_config
            .delete_custom_in(&txn, key)
            .await?;
        transaction::commit(txn).await?;
        state.runtime_config().remove(key);
        invalidate_dependent_public_config_caches(key);
        state
            .config_sync()
            .publish_reload(
                [key.to_string()],
                aster_forge_config::ConfigNotificationSource::Api,
            )
            .await
            .map_err(super::runtime::map_config_core_error)
    }
    .await;
    record_config_mutation_result(state, "delete", result.is_ok(), 1);
    result?;
    tracing::debug!(key, "deleted runtime config");
    Ok(())
}

/// Same as [`delete`], plus an `AdminDeleteConfig` audit entry with the acting
/// admin's context.
pub async fn delete_with_audit(
    state: &impl SharedRuntimeState,
    key: &str,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let config = get_by_key(state, key).await?;
    delete(state, key).await?;
    audit::log(
        state,
        audit_ctx,
        audit::AuditAction::AdminDeleteConfig,
        crate::services::ops::audit::AuditEntityType::SystemConfig,
        Some(config.id),
        Some(key),
        None,
    )
    .await;
    Ok(())
}

/// Same as [`set`], plus a `ConfigUpdate` audit entry with the acting admin's context.
pub async fn set_with_audit(
    state: &impl SharedRuntimeState,
    key: &str,
    value: &ConfigValue,
    updated_by: i64,
    audit_ctx: &AuditContext,
) -> Result<SystemConfig> {
    set_with_audit_and_visibility(state, key, value, None, updated_by, audit_ctx).await
}

/// Same as [`set_with_audit`], but additionally overrides the entry visibility;
/// only custom (non-registry) keys accept a visibility change.
pub async fn set_with_audit_and_visibility(
    state: &impl SharedRuntimeState,
    key: &str,
    value: &ConfigValue,
    visibility: Option<ConfigVisibility>,
    updated_by: i64,
    audit_ctx: &AuditContext,
) -> Result<SystemConfig> {
    validate_visibility_target(key, visibility)?;
    let value = value.clone();
    let normalized_value = CONFIG_REGISTRY
        .value_to_storage_for_key(state.runtime_config().as_ref(), key, &value)
        .map_err(AsterError::from)?;

    let prior_visibility = state
        .forge_stores()
        .system_config
        .find(key)
        .await?
        .map(|config| config.visibility);
    let changed =
        upsert_config_and_apply_dependents(state, key, &normalized_value, visibility, updated_by)
            .await?;
    let config = changed
        .iter()
        .find(|item| item.key == key)
        .cloned()
        .ok_or_else(|| AsterError::internal_error(format!("saved config key '{key}' missing")))?;

    for changed_config in &changed {
        invalidate_dependent_public_config_caches(&changed_config.key);
    }
    publish_config_reload(
        state,
        changed.iter().map(|changed_config| &changed_config.key),
        "upsert",
    )
    .await?;

    for changed_config in &changed {
        let audit_prior_visibility = if changed_config.key == key {
            prior_visibility
        } else {
            Some(changed_config.visibility)
        };
        audit_config_update(state, audit_ctx, changed_config, audit_prior_visibility).await;
    }

    Ok(config.into())
}

async fn publish_config_reload<'a>(
    state: &impl SharedRuntimeState,
    keys: impl IntoIterator<Item = &'a String>,
    operation: &'static str,
) -> Result<()> {
    let keys = keys.into_iter().cloned().collect::<Vec<_>>();
    let changed_keys = u64::try_from(keys.len()).unwrap_or(u64::MAX);
    let result = state
        .config_sync()
        .publish_reload(keys, aster_forge_config::ConfigNotificationSource::Api)
        .await
        .map_err(super::runtime::map_config_core_error);
    record_config_mutation_result(state, operation, result.is_ok(), changed_keys);
    result
}

fn record_config_mutation_result(
    state: &impl SharedRuntimeState,
    operation: &'static str,
    ok: bool,
    changed_keys: u64,
) {
    state.metrics().record_config_mutation(
        "api",
        operation,
        if ok { "ok" } else { "error" },
        changed_keys,
    );
}

async fn audit_config_update(
    state: &impl SharedRuntimeState,
    audit_ctx: &AuditContext,
    config: &SystemConfigEntry,
    prior_visibility: Option<ConfigVisibility>,
) {
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::ConfigUpdate,
        audit::AuditEntityType::SystemConfig,
        Some(config.id),
        Some(&config.key),
        || {
            let audit_value = if config.is_sensitive {
                "***REDACTED***".to_string()
            } else {
                config_value_audit_string(
                    config.value_type,
                    config.value.clone(),
                    config.is_sensitive,
                    |error| tracing::warn!(%error, "invalid stored config value for audit"),
                )
            };
            audit::details(audit::ConfigUpdateDetails {
                value: &audit_value,
                visibility: config.visibility,
                prior_visibility,
            })
        },
    )
    .await;
}

fn validate_visibility_target(key: &str, visibility: Option<ConfigVisibility>) -> Result<()> {
    if visibility.is_some() && CONFIG_REGISTRY.contains_key(key) {
        return Err(AsterError::validation_error(
            "visibility can only be changed for custom configuration",
        ));
    }
    Ok(())
}

async fn upsert_config_and_apply_dependents(
    state: &impl SharedRuntimeState,
    key: &str,
    value: &str,
    visibility: Option<ConfigVisibility>,
    updated_by: i64,
) -> Result<Vec<SystemConfigEntry>> {
    let store = &state.forge_stores().system_config;
    let txn = transaction::begin(state.writer_db()).await?;
    let result = async {
        if key == auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY
            || key == auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY
        {
            auth_policy_repo::acquire_login_method_lock(store, &txn).await?;
        }
        ensure_at_least_one_login_method(store, &txn, key, value).await?;
        let saved = store
            .upsert_in(
                &txn,
                SystemConfigUpsert {
                    key,
                    value,
                    visibility,
                    sensitivity: None,
                    updated_by: Some(updated_by),
                },
            )
            .await?;
        let mut changed = vec![CONFIG_REGISTRY.apply_definition(saved)];
        if key != auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY
            && mail_config_change_disables_email_code_mfa(state, key, value)
        {
            let disabled = store
                .upsert_in(
                    &txn,
                    SystemConfigUpsert {
                        key: auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
                        value: "false",
                        visibility: None,
                        sensitivity: None,
                        updated_by: Some(updated_by),
                    },
                )
                .await?;
            changed.push(CONFIG_REGISTRY.apply_definition(disabled));
        }
        Ok::<_, AsterError>(changed)
    }
    .await;

    match result {
        Ok(changed) => {
            transaction::commit(txn).await?;
            for item in &changed {
                state.runtime_config().apply(item.clone());
            }
            Ok(changed)
        }
        Err(error) => {
            transaction::rollback(txn).await?;
            Err(error)
        }
    }
}

async fn ensure_at_least_one_login_method(
    store: &SystemConfigStore,
    txn: &impl InTransaction,
    key: &str,
    requested_value: &str,
) -> Result<()> {
    if key != auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY
        && key != auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY
    {
        return Ok(());
    }

    let password_enabled = login_method_value(
        store,
        txn,
        auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
        key,
        requested_value,
        auth_runtime::DEFAULT_AUTH_PASSWORD_LOGIN_ENABLED,
    )
    .await?;
    let passkey_enabled = login_method_value(
        store,
        txn,
        auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY,
        key,
        requested_value,
        auth_runtime::DEFAULT_AUTH_PASSKEY_LOGIN_ENABLED,
    )
    .await?;
    if password_enabled || passkey_enabled {
        return Ok(());
    }

    let external_provider_available = external_auth_provider_repo::find_enabled(txn)
        .await?
        .into_iter()
        .any(|provider| default_registry().contains(provider.provider_kind));
    if external_provider_available {
        return Ok(());
    }

    Err(AsterError::validation_error(
        "at least one enabled external auth provider is required before disabling all built-in login methods",
    ))
}

async fn login_method_value(
    store: &SystemConfigStore,
    txn: &impl InTransaction,
    method_key: &str,
    requested_key: &str,
    requested_value: &str,
    default: bool,
) -> Result<bool> {
    if method_key == requested_key {
        return Ok(auth_runtime::parse_bool_str(requested_value).unwrap_or(default));
    }
    Ok(config_repo::find_locked_in(store, txn, method_key)
        .await?
        .and_then(|model| auth_runtime::parse_bool_str(&model.value))
        .unwrap_or(default))
}

fn mail_config_change_disables_email_code_mfa(
    state: &impl SharedRuntimeState,
    key: &str,
    value: &str,
) -> bool {
    if !matches!(
        key,
        mail::MAIL_SMTP_HOST_KEY
            | mail::MAIL_FROM_ADDRESS_KEY
            | mail::MAIL_SMTP_USERNAME_KEY
            | mail::MAIL_SMTP_PASSWORD_KEY
    ) {
        return false;
    }
    if !state.runtime_config().get_bool_or(
        auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
        auth_runtime::DEFAULT_AUTH_EMAIL_CODE_LOGIN_ENABLED,
    ) {
        return false;
    }

    let lookup = |lookup_key: &str| {
        if lookup_key == key {
            value.to_string()
        } else {
            state.runtime_config().get(lookup_key).unwrap_or_default()
        }
    };
    let settings = aster_forge_mail::MailRuntimeSettings {
        smtp_host: lookup(mail::MAIL_SMTP_HOST_KEY),
        smtp_port: state
            .runtime_config()
            .get(mail::MAIL_SMTP_PORT_KEY)
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or(aster_forge_mail::DEFAULT_MAIL_SMTP_PORT),
        smtp_username: lookup(mail::MAIL_SMTP_USERNAME_KEY),
        smtp_password: lookup(mail::MAIL_SMTP_PASSWORD_KEY),
        from_address: lookup(mail::MAIL_FROM_ADDRESS_KEY),
        from_name: state
            .runtime_config()
            .get(mail::MAIL_FROM_NAME_KEY)
            .unwrap_or_default(),
        encryption_enabled: state.runtime_config().get_bool_or(
            mail::MAIL_SECURITY_KEY,
            aster_forge_mail::DEFAULT_MAIL_SECURITY,
        ),
    };

    !settings.is_ready_for_delivery()
}

pub(super) fn invalidate_dependent_public_config_caches(key: &str) {
    match key {
        MEDIA_PROCESSING_REGISTRY_JSON_KEY => {
            super::public::invalidate_public_thumbnail_support_cache();
            super::public::invalidate_public_media_data_support_cache();
        }
        MEDIA_METADATA_ENABLED_KEY | MEDIA_METADATA_MAX_SOURCE_BYTES_KEY => {
            super::public::invalidate_public_media_data_support_cache();
        }
        _ => {}
    }
}

pub(super) fn invalidate_all_dependent_public_config_caches() {
    super::public::invalidate_public_thumbnail_support_cache();
    super::public::invalidate_public_media_data_support_cache();
}

#[cfg(test)]
mod tests {
    use super::login_method_value;
    use crate::config::auth_runtime;
    use std::sync::Arc;

    use aster_forge_config::{ConfigChangeNotifier, ConfigNotificationSource};

    use super::{delete, set};
    use crate::runtime::PrimaryAppState;

    async fn test_state() -> (PrimaryAppState, aster_forge_config::ConfigNotification) {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("config sync service test database should connect")
        .writer()
        .clone();
        let forge_stores = crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("config sync service test migrations should apply");
        crate::db::repository::config_repo::ensure_defaults_with_env(
            &db,
            &forge_stores.system_config,
            &|_| None,
        )
        .await
        .expect("config sync service test defaults should load");
        let runtime_config = Arc::new(crate::config::RuntimeConfig::new());
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .expect("config sync service runtime config should load");
        let cache = aster_forge_cache::create_cache(
            &aster_forge_cache::CacheConfig::default(),
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("the test cache should build");
        let notifier = Arc::new(aster_forge_config::InMemoryConfigNotifier::default());
        let subscription = notifier
            .subscribe()
            .await
            .expect("config sync service test should subscribe");
        let config_sync = aster_forge_config::ConfigSyncRuntime::with_notifier_for_test(
            crate::config::PRODUCT_NAMESPACE,
            "service-test-runtime",
            notifier as aster_forge_config::SharedConfigChangeNotifier,
        );
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        (
            PrimaryAppState {
                audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
                db_handles: aster_forge_db::DbHandles::single(db),
                forge_stores: forge_stores.clone(),
                rate_limiter: crate::runtime::test_support::memory_rate_limiter().await,
                driver_registry: Arc::new(
                    crate::storage::DriverRegistry::noop(crate::storage::test_clock())
                        .expect("built-in storage connector registry"),
                ),
                runtime_config,
                policy_snapshot: Arc::new(crate::storage::PolicySnapshot::new()),
                config: Arc::new(crate::config::Config::default()),
                cache,
                config_sync,
                metrics: aster_drive_metrics::NoopMetrics::arc(),
                mail_sender: aster_forge_mail::memory_sender(),
                storage_change_bus,
                storage_event_streams: Default::default(),
                background_task_dispatch_wakeup: aster_forge_tasks::TaskWakeup::default(),
                remote_protocol: PrimaryAppState::new_remote_protocol(forge_stores.clock.clone()),
            },
            subscription,
        )
    }

    async fn next_reload(
        subscription: &mut aster_forge_config::ConfigNotification,
    ) -> aster_forge_config::ConfigReloadMessage {
        tokio::time::timeout(std::time::Duration::from_secs(1), subscription.recv())
            .await
            .expect("config mutation should publish reload notification")
            .expect("config reload notification should be readable")
            .reload_message()
            .clone()
    }

    #[tokio::test]
    async fn set_publishes_api_reload_for_saved_key() {
        let (state, mut subscription) = test_state().await;

        set(&state, "custom.feature", "enabled", 1)
            .await
            .expect("custom config should save");

        let message = next_reload(&mut subscription).await;
        assert_eq!(message.keys, vec!["custom.feature"]);
        assert_eq!(message.source, ConfigNotificationSource::Api);
    }

    #[tokio::test]
    async fn delete_publishes_api_reload_for_deleted_key() {
        let (state, mut subscription) = test_state().await;
        state
            .forge_stores
            .system_config
            .upsert(aster_forge_config::SystemConfigUpsert {
                key: "custom.delete_me",
                value: "value",
                visibility: None,
                sensitivity: None,
                updated_by: Some(1),
            })
            .await
            .expect("custom config should seed");

        delete(&state, "custom.delete_me")
            .await
            .expect("custom config should delete");

        let message = next_reload(&mut subscription).await;
        assert_eq!(message.keys, vec!["custom.delete_me"]);
        assert_eq!(message.source, ConfigNotificationSource::Api);
    }

    #[tokio::test]
    async fn dependent_update_publishes_all_changed_keys_once() {
        let (state, mut subscription) = test_state().await;
        for (key, value) in [
            (crate::config::mail::MAIL_SMTP_HOST_KEY, "smtp.example.com"),
            (
                crate::config::mail::MAIL_FROM_ADDRESS_KEY,
                "drive@example.com",
            ),
            (crate::config::mail::MAIL_SMTP_USERNAME_KEY, "drive"),
            (crate::config::mail::MAIL_SMTP_PASSWORD_KEY, "secret"),
            (
                crate::config::auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
                "true",
            ),
        ] {
            let model = state
                .forge_stores
                .system_config
                .upsert(aster_forge_config::SystemConfigUpsert {
                    key: key,
                    value: value,
                    visibility: None,
                    sensitivity: None,
                    updated_by: Some(1),
                })
                .await
                .expect("dependent config should seed");
            state.runtime_config().apply(model);
        }

        set(&state, crate::config::mail::MAIL_SMTP_HOST_KEY, "", 1)
            .await
            .expect("mail config should update and disable email-code MFA");

        let message = next_reload(&mut subscription).await;
        assert_eq!(
            message.keys,
            vec![
                crate::config::auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY.to_string(),
                crate::config::mail::MAIL_SMTP_HOST_KEY.to_string(),
            ]
        );
        assert_eq!(message.source, ConfigNotificationSource::Api);
    }

    #[tokio::test]
    async fn email_code_mfa_requires_complete_mail_settings() {
        let (state, _subscription) = test_state().await;

        let error = set(
            &state,
            crate::config::auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
            "true",
            1,
        )
        .await
        .expect_err("email-code MFA must reject incomplete mail settings");
        assert!(
            error
                .message()
                .contains("email code MFA requires complete SMTP mail configuration")
        );

        for (key, value) in [
            (crate::config::mail::MAIL_SMTP_HOST_KEY, "smtp.example.com"),
            (
                crate::config::mail::MAIL_FROM_ADDRESS_KEY,
                "drive@example.com",
            ),
            (crate::config::mail::MAIL_SMTP_USERNAME_KEY, "drive"),
            (crate::config::mail::MAIL_SMTP_PASSWORD_KEY, "secret"),
        ] {
            let model = state
                .forge_stores
                .system_config
                .upsert(aster_forge_config::SystemConfigUpsert {
                    key: key,
                    value: value,
                    visibility: None,
                    sensitivity: None,
                    updated_by: Some(1),
                })
                .await
                .unwrap();
            state.runtime_config().apply(model);
        }

        let saved = set(
            &state,
            crate::config::auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
            "true",
            1,
        )
        .await
        .expect("email-code MFA should accept complete mail settings");
        assert_eq!(
            saved.value,
            aster_forge_config::ConfigValue::String("true".to_string())
        );
    }

    #[tokio::test]
    async fn cannot_disable_both_builtin_login_methods_without_external_provider() {
        let (state, _subscription) = test_state().await;

        set(
            &state,
            auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
            "false",
            1,
        )
        .await
        .expect("disabling the first built-in login method should be allowed");

        let error = set(
            &state,
            auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY,
            "false",
            1,
        )
        .await
        .expect_err("the last built-in login method must require an external provider");
        assert!(error.message().contains("enabled external auth provider"));
        assert_eq!(
            state
                .runtime_config()
                .get(auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY),
            Some("true".to_string())
        );
    }

    #[tokio::test]
    async fn login_method_values_use_shared_bool_parsing_and_defaults() {
        let (state, _subscription) = test_state().await;
        state
            .forge_stores
            .system_config
            .upsert(aster_forge_config::SystemConfigUpsert {
                key: auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY,
                value: "on",
                visibility: None,
                sensitivity: None,
                updated_by: Some(1),
            })
            .await
            .unwrap();
        let txn = aster_forge_db::transaction::begin(state.writer_db())
            .await
            .unwrap();

        assert!(
            login_method_value(
                &state.forge_stores.system_config,
                &txn,
                auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY,
                auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
                "false",
                false,
            )
            .await
            .unwrap()
        );
        assert!(
            login_method_value(
                &state.forge_stores.system_config,
                &txn,
                auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
                auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
                "invalid",
                true,
            )
            .await
            .unwrap()
        );
        aster_forge_db::transaction::commit(txn).await.unwrap();
    }
}
