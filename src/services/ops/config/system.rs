//! 系统配置的管理端读写入口：upsert/delete、注册表元数据投影、登录方式与邮件
//! 依赖联动、公开缓存失效、reload 通知发布以及配置变更审计。

use crate::config::definitions::CONFIG_REGISTRY;
use crate::config::media_processing::MEDIA_PROCESSING_REGISTRY_JSON_KEY;
use crate::config::operations::{MEDIA_METADATA_ENABLED_KEY, MEDIA_METADATA_MAX_SOURCE_BYTES_KEY};
use crate::config::system_config as shared_system_config;
use crate::config::{auth_runtime, mail};
use crate::db::repository::{config_repo, external_auth_provider_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit::{self, AuditContext};
use aster_forge_api::{CursorPage, IdCursor, PageLimit};
use aster_forge_config::system::{
    ConfigSource, ConfigValue, ConfigValueType, ConfigVisibility, PresentedSystemConfig,
    SystemConfigEntry, SystemConfigStore, SystemConfigStoreError, config_value_audit_string,
};
use aster_forge_db::transaction;
use aster_forge_external_auth::provider::default_registry;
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

impl SystemConfig {
    fn from_presented(mut presented: PresentedSystemConfig) -> Self {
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

impl From<SystemConfigEntry> for SystemConfig {
    fn from(entry: SystemConfigEntry) -> Self {
        let presented = entry.present(|error| {
            tracing::warn!(
                error = %error,
                "invalid stored config value; returning an empty presentation value"
            );
        });
        Self::from_presented(presented)
    }
}

/// Lists config entries ordered by id with keyset pagination and registry metadata applied.
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    after_id: Option<i64>,
) -> Result<CursorPage<SystemConfig, IdCursor>> {
    let cursor = after_id.map(|id| IdCursor { id });
    let page = state
        .system_config()
        .list_page(limit, cursor.as_ref())
        .await
        .map_err(map_store_error)?;
    let items = page
        .items
        .into_iter()
        .map(apply_system_config_definition)
        .map(Into::into)
        .collect();
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Returns one config entry with registry definition metadata applied, or a
/// record-not-found error when the key is absent.
pub async fn get_by_key(state: &impl SharedRuntimeState, key: &str) -> Result<SystemConfig> {
    state
        .system_config()
        .find(key)
        .await
        .map_err(map_store_error)?
        .map(apply_system_config_definition)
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
    CONFIG_REGISTRY
        .value_to_storage_for_key(state.runtime_config().values(), key, &value)
        .map_err(AsterError::from)?;

    let changed =
        upsert_config_and_apply_dependents(state, key, &value, visibility, updated_by).await?;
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
        let store = state.system_config();
        transaction::with_transaction(state.writer_db(), async |txn| {
            config_repo::delete_by_key_in(store, txn, key).await
        })
        .await?;
        state.runtime_config().remove(key);
        invalidate_dependent_public_config_caches(key);
        state
            .config_sync()
            .publish_reload([key.to_string()])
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
    CONFIG_REGISTRY
        .value_to_storage_for_key(state.runtime_config().values(), key, value)
        .map_err(AsterError::from)?;

    let prior_visibility = state
        .system_config()
        .find(key)
        .await
        .map_err(map_store_error)?
        .map(|config| config.visibility);
    let changed =
        upsert_config_and_apply_dependents(state, key, value, visibility, updated_by).await?;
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
        .publish_reload(keys)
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
                    config.sensitivity(),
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
    value: &ConfigValue,
    visibility: Option<ConfigVisibility>,
    updated_by: i64,
) -> Result<Vec<SystemConfigEntry>> {
    let store = state.system_config();
    let normalized_value = CONFIG_REGISTRY
        .value_to_storage_for_key(state.runtime_config().values(), key, value)
        .map_err(AsterError::from)?
        .as_str()
        .to_string();
    let changed = transaction::with_transaction(state.writer_db(), async |txn| {
        if key == auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY
            || key == auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY
        {
            let _locked = store
                .lock_key_in(txn, auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY)
                .await
                .map_err(map_store_error)?;
        }
        ensure_at_least_one_login_method(store, txn, key, &normalized_value).await?;
        let saved = config_repo::upsert_value_in(
            store,
            txn,
            key,
            value,
            visibility,
            None,
            Some(updated_by),
        )
        .await?;
        let mut changed = vec![apply_system_config_definition(saved)];
        if key != auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY
            && mail_config_change_disables_email_code_mfa(state, key, &normalized_value)
        {
            let disabled = config_repo::upsert_in(
                store,
                txn,
                auth_runtime::AUTH_EMAIL_CODE_LOGIN_ENABLED_KEY,
                "false",
                None,
                None,
                Some(updated_by),
            )
            .await?;
            changed.push(apply_system_config_definition(disabled));
        }
        Ok::<_, AsterError>(changed)
    })
    .await?;
    for item in &changed {
        state.runtime_config().apply(item.clone());
    }
    Ok(changed)
}

async fn ensure_at_least_one_login_method(
    store: &SystemConfigStore,
    txn: &impl aster_forge_db::transaction::InTransaction,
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
    txn: &impl aster_forge_db::transaction::InTransaction,
    method_key: &str,
    requested_key: &str,
    requested_value: &str,
    default: bool,
) -> Result<bool> {
    if method_key == requested_key {
        return Ok(auth_runtime::parse_bool_str(requested_value).unwrap_or(default));
    }
    Ok(store
        .find_in(txn, method_key)
        .await
        .map_err(map_store_error)?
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
            .and_then(|raw| raw.parse::<aster_forge_mail::SmtpPort>().ok())
            .unwrap_or(aster_forge_mail::DEFAULT_MAIL_SMTP_PORT),
        smtp_username: lookup(mail::MAIL_SMTP_USERNAME_KEY),
        smtp_password: lookup(mail::MAIL_SMTP_PASSWORD_KEY),
        from_address: lookup(mail::MAIL_FROM_ADDRESS_KEY),
        from_name: state
            .runtime_config()
            .get(mail::MAIL_FROM_NAME_KEY)
            .unwrap_or_default(),
        security: if state.runtime_config().get_bool_or(
            mail::MAIL_SECURITY_KEY,
            aster_forge_mail::DEFAULT_MAIL_SECURITY.encrypts(),
        ) {
            aster_forge_mail::MailSecurity::Auto
        } else {
            aster_forge_mail::MailSecurity::Plaintext
        },
    };

    !settings.is_ready_for_delivery()
}

fn apply_system_config_definition(config: SystemConfigEntry) -> SystemConfigEntry {
    shared_system_config::apply_definition(config)
}

fn map_store_error(error: SystemConfigStoreError) -> AsterError {
    config_repo::map_public_store_error(error)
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
    use aster_drive_migration::system_clock;
    use aster_forge_config::system::{SystemConfigStore, SystemConfigStoreConfig};
    use aster_forge_db::schema::ForgeStore;

    async fn test_store() -> (sea_orm::DatabaseConnection, SystemConfigStore) {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("config service test db should connect");
        let ready = aster_drive_migration::Migrator::run(
            &db,
            aster_drive_migration::MigrationContext::without_mfa_key(system_clock()),
        )
        .await
        .expect("config service test migrations should run");
        let store = SystemConfigStore::connect(
            &ready,
            SystemConfigStoreConfig::new(
                &crate::config::definitions::CONFIG_REGISTRY,
                crate::config::definitions::DEPRECATED_SYSTEM_CONFIG_KEYS,
            ),
        )
        .expect("system config store should connect");
        (db, store)
    }

    #[tokio::test]
    async fn login_method_values_use_shared_bool_parsing_and_defaults() {
        let (db, store) = test_store().await;
        store
            .ensure_system_value_if_missing(auth_runtime::AUTH_PASSKEY_LOGIN_ENABLED_KEY, "true")
            .await
            .expect("passkey login setting should seed");
        aster_forge_db::transaction::with_transaction(&db, async |txn| {
            assert!(
                login_method_value(
                    &store,
                    txn,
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
                    &store,
                    txn,
                    auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
                    auth_runtime::AUTH_PASSWORD_LOGIN_ENABLED_KEY,
                    "invalid",
                    true,
                )
                .await
                .unwrap()
            );
            Ok::<_, crate::errors::AsterError>(())
        })
        .await
        .unwrap();
    }
}
