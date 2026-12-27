//! 配置子模块：`runtime_config`。

use std::collections::HashMap;
use std::sync::Arc;

use aster_forge_auth::credentials::{PasswordHashConcurrency, PasswordHashRuntime};
use aster_forge_config::system::{
    DerivedConfig, SYSTEM_CONFIG_VALUE_MAX_BYTES, SyncRuntimeConfig, SystemConfigEntry,
    SystemConfigStore,
};
use aster_forge_middleware::cors::RuntimeCorsPolicy;
use parking_lot::RwLock;

use crate::config::audit::AuditLogRuntimeSettings;
use crate::config::avatar_render::AvatarRenderRuntime;
use crate::config::bool_like::parse_bool_like;
use crate::config::cors::build_cors_policy;
use crate::config::definitions::{CONFIG_REGISTRY, Product};
use crate::config::system_config::apply_definition;
use crate::errors::{AsterError, Result};

/// Shared runtime configuration state for a running process.
///
/// Holds the typed system_config cache, the derived values that follow it, and
/// instance-owned resources (refresh coordination, password hashing, avatar
/// rendering) that survive configuration reloads.
pub struct RuntimeConfig {
    values: Arc<SyncRuntimeConfig<Product>>,
    audit_log_settings: DerivedConfig<AuditLogRuntimeSettings>,
    cors_policy: DerivedConfig<RuntimeCorsPolicy>,
    entries: RwLock<HashMap<String, SystemConfigEntry>>,
    password_hash_runtime: PasswordHashRuntime,
    avatar_render_runtime: AvatarRenderRuntime,
}

struct InitialState {
    values: Arc<SyncRuntimeConfig<Product>>,
    audit_log_settings: DerivedConfig<AuditLogRuntimeSettings>,
    cors_policy: DerivedConfig<RuntimeCorsPolicy>,
}

impl InitialState {
    #[expect(
        clippy::expect_used,
        reason = "the empty startup snapshot only contains every setting's validated default"
    )]
    fn new() -> Self {
        let loaded = SyncRuntimeConfig::<Product>::load_at_startup(Vec::new());
        let audit_log_settings = DerivedConfig::new(&loaded, AuditLogRuntimeSettings::build)
            .expect("validated audit log defaults must build");
        let cors_policy = DerivedConfig::new(&loaded, build_cors_policy)
            .expect("validated CORS defaults must build");
        let values = loaded.into_config();
        Self {
            values,
            audit_log_settings,
            cors_policy,
        }
    }
}

impl RuntimeConfig {
    /// Creates an empty runtime config with default instance resources.
    pub fn new() -> Self {
        let state = InitialState::new();
        Self {
            values: state.values,
            audit_log_settings: state.audit_log_settings,
            cors_policy: state.cors_policy,
            entries: RwLock::new(HashMap::new()),
            password_hash_runtime: PasswordHashRuntime::default(),
            avatar_render_runtime: AvatarRenderRuntime::default(),
        }
    }

    /// Like [`RuntimeConfig::new`], but caps concurrent password hashing at
    /// `max_concurrency`.
    pub fn with_password_hash_max_concurrency(max_concurrency: usize) -> Result<Self> {
        Self::with_password_hash_policy(
            max_concurrency,
            aster_forge_crypto::PasswordHashPolicy::default(),
        )
    }

    /// Like [`RuntimeConfig::with_password_hash_max_concurrency`], but also
    /// pins the Argon2 password hashing policy used for verification.
    pub fn with_password_hash_policy(
        max_concurrency: usize,
        policy: aster_forge_crypto::PasswordHashPolicy,
    ) -> Result<Self> {
        let state = InitialState::new();
        let concurrency = password_hash_concurrency(max_concurrency)?;
        Ok(Self {
            values: state.values,
            audit_log_settings: state.audit_log_settings,
            cors_policy: state.cors_policy,
            entries: RwLock::new(HashMap::new()),
            password_hash_runtime: PasswordHashRuntime::with_policy(concurrency, policy),
            avatar_render_runtime: AvatarRenderRuntime::default(),
        })
    }

    /// The typed runtime config cache; settings are read with `KEY.read(values())`.
    pub fn values(&self) -> &Arc<SyncRuntimeConfig<Product>> {
        &self.values
    }

    /// Reloads the snapshot from the authoritative system config store, refusing any stored value
    /// that does not parse or exceeds the row value cap before replacing the cache. Existing
    /// keys not present in the store are dropped; instance-owned resources are untouched.
    pub async fn reload(&self, store: &SystemConfigStore) -> Result<()> {
        let configs = store.list_all().await?;
        self.replace_entries(configs)
    }

    /// Validates every stored system value against the registry and row cap, then replaces the
    /// snapshot from `configs`.
    pub fn replace_entries(&self, configs: Vec<SystemConfigEntry>) -> Result<()> {
        let snapshot = aster_forge_config::system::SyncConfigSnapshot::<Product>::from_configs(
            configs.clone(),
        );
        for entry in &configs {
            if entry.value.len() > SYSTEM_CONFIG_VALUE_MAX_BYTES {
                return Err(AsterError::config_error(format!(
                    "the stored system setting {} is refused: must be at most {SYSTEM_CONFIG_VALUE_MAX_BYTES} bytes",
                    entry.key
                )));
            }
            if entry.source == aster_forge_config::system::ConfigSource::System
                && CONFIG_REGISTRY.contains_key(&entry.key)
            {
                CONFIG_REGISTRY
                    .normalize_value(&snapshot, &entry.key, &entry.value)
                    .map_err(|error| {
                        AsterError::config_error(format!(
                            "the stored system setting {} is refused: {error}",
                            entry.key
                        ))
                    })?;
            }
        }
        self.values.replace(configs.clone());
        *self.entries.write() = configs
            .into_iter()
            .map(|entry| (entry.key.clone(), entry))
            .collect();
        Ok(())
    }

    /// Full stored config row for `key`, including metadata such as value
    /// type, visibility, and the `requires_restart` flag.
    pub fn get_model(&self, key: &str) -> Option<SystemConfigEntry> {
        self.entries.read().get(key).cloned()
    }

    /// Raw stored string value for `key`, without type conversion.
    pub fn get(&self, key: &str) -> Option<String> {
        self.entries
            .read()
            .get(key)
            .map(|entry| entry.value.clone())
    }

    /// Stored value for `key` parsed as a boolean; `None` when missing or not
    /// a valid boolean.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).as_deref().and_then(parse_bool_like)
    }

    /// Stored value for `key` parsed as an integer; `None` when missing or
    /// unparseable.
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.get(key)?.trim().parse().ok()
    }

    /// Stored value for `key` parsed as a non-negative integer; `None` when
    /// missing, negative, or unparseable.
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.trim().parse().ok()
    }

    /// String value for `key`, or `default` when the key is missing.
    pub fn get_string_or(&self, key: &str, default: &str) -> String {
        self.get(key).unwrap_or_else(|| default.to_string())
    }

    /// Boolean value for `key`, or `default` when missing or invalid.
    pub fn get_bool_or(&self, key: &str, default: bool) -> bool {
        self.get_bool(key).unwrap_or(default)
    }

    /// The CORS policy, as Forge's CORS middleware takes it.
    pub fn cors_policy(&self) -> Arc<RuntimeCorsPolicy> {
        self.cors_policy.get()
    }

    /// Whether the audit hot path should record `action`, using the
    /// precompiled scope rebuilt on audit config changes.
    pub fn should_record_audit_action(
        &self,
        action: aster_drive_model::types::AuditAction,
    ) -> bool {
        self.audit_log_settings.get().should_record(action)
    }

    /// Bounded Argon2 hashing runtime shared by all verification requests.
    pub fn password_hash_runtime(&self) -> &PasswordHashRuntime {
        &self.password_hash_runtime
    }

    /// Concurrency-bounded avatar rendering runtime shared by the process.
    pub fn avatar_render_runtime(&self) -> &AvatarRenderRuntime {
        &self.avatar_render_runtime
    }

    /// Integer value for `key`, or `default` when missing or unparseable.
    pub fn get_i64_or(&self, key: &str, default: i64) -> i64 {
        self.get_i64(key).unwrap_or(default)
    }

    /// Non-negative integer value for `key`, or `default` when missing,
    /// negative, or unparseable.
    pub fn get_u64_or(&self, key: &str, default: u64) -> u64 {
        self.get_u64(key).unwrap_or(default)
    }

    /// Hot-applies one config change (e.g. from a config-sync event).
    ///
    /// Rows marked `requires_restart` keep their existing value in the
    /// snapshot; the derived audit and CORS values follow the cache.
    pub fn apply(&self, config: SystemConfigEntry) {
        let config = apply_definition(config);
        if let Some(aster_forge_config::system::RuntimeConfigChange::Upserted(entry)) =
            self.values.apply(config)
        {
            self.entries.write().insert(entry.key.clone(), entry);
        }
    }

    /// Removes `key` from the snapshot, hiding it from all readers; the
    /// derived audit and CORS values follow the cache.
    pub fn remove(&self, key: &str) {
        if self.values.remove(key).is_some() {
            self.entries.write().remove(key);
        }
    }
}

fn password_hash_concurrency(max_concurrency: usize) -> Result<PasswordHashConcurrency> {
    let value = u64::try_from(max_concurrency)
        .map_err(|_| AsterError::config_error("password hash max concurrency is out of range"))?;
    PasswordHashConcurrency::try_from(value).map_err(|error| {
        AsterError::config_error(format!("password hash max concurrency: {error}"))
    })
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::RuntimeConfig;
    use crate::config::definitions::CONFIG_CATEGORY_SITE;
    use aster_forge_config::system::{
        ConfigSource, ConfigValueType, ConfigVisibility, SystemConfigEntry,
    };

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn model(key: &str, value: &str, requires_restart: bool) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: ConfigVisibility::Private,
            namespace: String::new(),
            category: CONFIG_CATEGORY_SITE.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[test]
    fn replace_loads_values_and_remove_hides_them() {
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .replace_entries(vec![model("webdav_enabled", "true", false)])
            .unwrap();
        assert_eq!(runtime_config.get_bool("webdav_enabled"), Some(true));

        runtime_config.remove("webdav_enabled");
        assert_eq!(runtime_config.get("webdav_enabled"), None);
    }

    #[test]
    fn replace_refuses_invalid_registered_values_and_keeps_previous_snapshot() {
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .replace_entries(vec![model("webdav_enabled", "true", false)])
            .unwrap();

        let error = runtime_config
            .replace_entries(vec![model("webdav_enabled", "maybe", false)])
            .unwrap_err();
        assert!(error.message().contains("webdav_enabled"));
        assert_eq!(runtime_config.get_bool("webdav_enabled"), Some(true));
    }

    #[test]
    fn apply_updates_existing_runtime_values() {
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .replace_entries(vec![model(
                "gravatar_base_url",
                "https://www.gravatar.com/avatar",
                false,
            )])
            .unwrap();

        runtime_config.apply(model(
            "gravatar_base_url",
            "https://mirror.example.com/avatar",
            false,
        ));

        assert_eq!(
            runtime_config.get("gravatar_base_url").as_deref(),
            Some("https://mirror.example.com/avatar")
        );
    }

    #[test]
    fn reload_and_apply_keep_precompiled_audit_scope_current() {
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .replace_entries(vec![
                model("audit_log_enabled", "true", false),
                model(
                    "audit_log_recorded_actions",
                    r#"["file_download","user_login"]"#,
                    false,
                ),
            ])
            .unwrap();

        assert!(
            runtime_config
                .should_record_audit_action(aster_drive_model::types::AuditAction::FileDownload)
        );

        runtime_config.apply(model(
            "audit_log_recorded_actions",
            r#"["user_login"]"#,
            false,
        ));
        assert!(
            runtime_config
                .should_record_audit_action(aster_drive_model::types::AuditAction::UserLogin)
        );
        assert!(
            !runtime_config
                .should_record_audit_action(aster_drive_model::types::AuditAction::FileDownload)
        );

        runtime_config.apply(model("audit_log_enabled", "false", false));
        assert!(
            !runtime_config
                .should_record_audit_action(aster_drive_model::types::AuditAction::UserLogin)
        );
    }

    #[test]
    fn apply_keeps_existing_value_when_config_requires_restart() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(model("test.requires_restart", "old", false));
        runtime_config.apply(model("test.requires_restart", "new", true));

        assert_eq!(
            runtime_config.get("test.requires_restart").as_deref(),
            Some("old")
        );
    }
}
