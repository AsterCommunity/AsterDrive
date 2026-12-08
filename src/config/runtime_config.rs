//! 配置子模块：`runtime_config`。

use std::sync::Arc;

use aster_forge_config::{DerivedConfig, RuntimeConfigChange, SyncRuntimeConfig};
use aster_forge_middleware::actix::cors::RuntimeCorsPolicy;

use crate::config::audit::AuditLogRuntimeSettings;
use crate::config::avatar_render::AvatarRenderRuntime;
use crate::config::cors::runtime_cors_policy;
use crate::errors::Result;
use aster_forge_auth::{PasswordHashConcurrency, PasswordHashRuntime};
use aster_forge_config::SystemConfigEntry;

/// Shared runtime configuration state for a running process.
///
/// Holds the system_config snapshot plus instance-owned resources (refresh
/// coordination, password hashing, avatar rendering) that survive
/// configuration reloads.
pub struct RuntimeConfig {
    // Instance-owned resource shared by requests and preserved across configuration reloads.
    refresh_coordinator: aster_forge_auth::RefreshCoordinator,
    snapshot: Arc<SyncRuntimeConfig>,
    audit_log_settings: DerivedConfig<AuditLogRuntimeSettings>,
    cors_policy: DerivedConfig<RuntimeCorsPolicy>,
    password_hash_runtime: PasswordHashRuntime,
    avatar_render_runtime: AvatarRenderRuntime,
}

impl RuntimeConfig {
    /// Creates an empty runtime config with default instance resources.
    pub fn new() -> Self {
        Self::with_password_hash_runtime(PasswordHashRuntime::default())
    }

    fn with_password_hash_runtime(password_hash_runtime: PasswordHashRuntime) -> Self {
        let snapshot = Arc::new(SyncRuntimeConfig::new());
        Self {
            refresh_coordinator: aster_forge_auth::RefreshCoordinator::default(),
            audit_log_settings: DerivedConfig::new(
                snapshot.clone(),
                AuditLogRuntimeSettings::from_snapshot,
            ),
            cors_policy: DerivedConfig::new(snapshot.clone(), runtime_cors_policy),
            snapshot,
            password_hash_runtime,
            avatar_render_runtime: AvatarRenderRuntime::default(),
        }
    }

    /// Like [`RuntimeConfig::new`], but caps concurrent password hashing at
    /// `max_concurrency`.
    pub fn with_password_hash_max_concurrency(max_concurrency: PasswordHashConcurrency) -> Self {
        Self::with_password_hash_policy(
            max_concurrency,
            aster_forge_crypto::PasswordHashPolicy::default(),
        )
    }

    /// Like [`RuntimeConfig::with_password_hash_max_concurrency`], but also
    /// pins the Argon2 password hashing policy used for verification.
    pub fn with_password_hash_policy(
        max_concurrency: PasswordHashConcurrency,
        policy: aster_forge_crypto::PasswordHashPolicy,
    ) -> Self {
        Self::with_password_hash_runtime(PasswordHashRuntime::with_policy(max_concurrency, policy))
    }

    /// Returns the bounded instance resource; reload preserves locks and shutdown state.
    pub fn refresh_coordinator(&self) -> &aster_forge_auth::RefreshCoordinator {
        &self.refresh_coordinator
    }

    /// The cached rows, for the periodic check of config sync.
    pub(crate) fn values(&self) -> &SyncRuntimeConfig {
        &self.snapshot
    }

    /// Reloads the snapshot from the system config store and returns what
    /// changed. Existing keys not present in the database are dropped;
    /// instance-owned resources are untouched.
    pub async fn reload(
        &self,
        store: &aster_forge_config::SystemConfigStore,
    ) -> Result<Vec<RuntimeConfigChange>> {
        Ok(self.snapshot.replace(store.list_all().await?))
    }

    /// Full stored config row for `key`, including metadata such as value
    /// type, visibility, and the `requires_restart` flag.
    pub fn get_model(&self, key: &str) -> Option<SystemConfigEntry> {
        self.snapshot.get_model(key)
    }

    /// Raw stored string value for `key`, without type conversion.
    pub fn get(&self, key: &str) -> Option<String> {
        self.snapshot.get(key)
    }

    /// Stored value for `key` parsed as a boolean; `None` when missing or not
    /// a valid boolean.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.snapshot.get_bool(key)
    }

    /// Stored value for `key` parsed as an integer; `None` when missing or
    /// unparseable.
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.snapshot.get_i64(key)
    }

    /// Stored value for `key` parsed as a non-negative integer; `None` when
    /// missing, negative, or unparseable.
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.snapshot.get_u64(key)
    }

    /// String value for `key`, or `default` when the key is missing.
    pub fn get_string_or(&self, key: &str, default: &str) -> String {
        self.snapshot.get_string_or(key, default)
    }

    /// Boolean value for `key`, or `default` when missing or invalid.
    pub fn get_bool_or(&self, key: &str, default: bool) -> bool {
        self.snapshot.get_bool_or(key, default)
    }

    /// Whether the audit hot path should record `action`, using the
    /// precompiled scope of the current configuration.
    pub fn should_record_audit_action(
        &self,
        action: aster_drive_model::types::AuditAction,
    ) -> bool {
        self.audit_log_settings.get().should_record(action)
    }

    /// The CORS policy of the current configuration.
    pub fn cors_policy(&self) -> Arc<RuntimeCorsPolicy> {
        self.cors_policy.get()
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
        self.snapshot.get_i64_or(key, default)
    }

    /// Non-negative integer value for `key`, or `default` when missing,
    /// negative, or unparseable.
    pub fn get_u64_or(&self, key: &str, default: u64) -> u64 {
        self.snapshot.get_u64_or(key, default)
    }

    /// Hot-applies one config change (e.g. from a config-sync event).
    ///
    /// Rows marked `requires_restart` keep their existing value in the
    /// snapshot.
    pub fn apply(&self, config: SystemConfigEntry) {
        self.snapshot.apply(config);
    }

    /// Removes `key` from the snapshot, hiding it from all readers.
    pub fn remove(&self, key: &str) {
        self.snapshot.remove(key);
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{RuntimeConfig, RuntimeConfigChange};
    use crate::config::definitions::CONFIG_CATEGORY_SITE;
    use crate::db;
    use aster_forge_config::SystemConfigEntry;
    use aster_forge_config::{ConfigSource, ConfigValueType};
    use aster_forge_db::DatabaseConfig;
    use chrono::Utc;

    async fn setup_db() -> crate::db::forge_stores::ForgeStores {
        let db = db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap()
        .writer()
        .clone();
        let forge_stores = crate::db::connection::migrate(
            &db,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap();
        crate::db::repository::config_repo::ensure_defaults_with_env(
            &db,
            &forge_stores.system_config,
            &|_| None,
        )
        .await
        .unwrap();
        forge_stores
    }

    fn model(key: &str, value: &str, requires_restart: bool) -> SystemConfigEntry {
        SystemConfigEntry {
            id: 1,
            key: key.to_string(),
            value: value.to_string(),
            value_type: ConfigValueType::String,
            requires_restart,
            is_sensitive: false,
            source: ConfigSource::System,
            visibility: aster_forge_config::ConfigVisibility::Private,
            namespace: String::new(),
            category: CONFIG_CATEGORY_SITE.to_string(),
            description: "test".to_string(),
            updated_at: Utc::now(),
            updated_by: None,
        }
    }

    #[tokio::test]
    async fn reload_loads_defaults_and_remove_hides_values() {
        let forge_stores = setup_db().await;
        let runtime_config = RuntimeConfig::new();

        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .unwrap();
        assert_eq!(runtime_config.get_bool("webdav_enabled"), Some(true));
        assert_eq!(runtime_config.get_i64("max_versions_per_file"), Some(10));

        runtime_config.remove("webdav_enabled");
        assert_eq!(runtime_config.get("webdav_enabled"), None);
    }

    #[tokio::test]
    async fn reload_reports_every_changed_key_once() {
        let forge_stores = setup_db().await;
        let runtime_config = RuntimeConfig::new();
        let store = &forge_stores.system_config;
        runtime_config.reload(store).await.unwrap();
        runtime_config.apply(model("test.deleted", "value", false));
        store
            .upsert(aster_forge_config::SystemConfigUpsert {
                key: "gravatar_base_url",
                value: "https://mirror.example.com/avatar",
                visibility: None,
                sensitivity: None,
                updated_by: None,
            })
            .await
            .unwrap();

        let mut changed: Vec<String> = runtime_config
            .reload(store)
            .await
            .unwrap()
            .into_iter()
            .map(|change| match change {
                RuntimeConfigChange::Upserted(config) => config.key,
                RuntimeConfigChange::Removed(key) => key,
            })
            .collect();
        changed.sort();

        assert_eq!(changed, ["gravatar_base_url", "test.deleted"]);
        assert!(runtime_config.reload(store).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn reload_preserves_shared_refresh_coordination_and_shutdown_state() {
        let forge_stores = setup_db().await;
        let runtime_config = RuntimeConfig::new();
        let coordinator = runtime_config.refresh_coordinator().clone();
        coordinator.close();
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .unwrap();
        assert!(runtime_config.refresh_coordinator().is_closed());
        assert_eq!(coordinator.active_requests(), 0);
        assert_eq!(coordinator.tracked_ids(), 0);
    }

    #[tokio::test]
    async fn apply_updates_existing_runtime_values() {
        let forge_stores = setup_db().await;
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .reload(&forge_stores.system_config)
            .await
            .unwrap();

        let mut updated = forge_stores
            .system_config
            .find("gravatar_base_url")
            .await
            .unwrap()
            .unwrap();
        updated.value = "https://mirror.example.com/avatar".to_string();

        runtime_config.apply(updated);

        assert_eq!(
            runtime_config.get("gravatar_base_url").as_deref(),
            Some("https://mirror.example.com/avatar")
        );
    }

    #[tokio::test]
    async fn reload_and_apply_keep_precompiled_audit_scope_current() {
        let forge_stores = setup_db().await;
        let runtime_config = RuntimeConfig::new();
        runtime_config
            .reload(&forge_stores.system_config)
            .await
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

    #[tokio::test]
    async fn apply_keeps_existing_value_when_config_requires_restart() {
        let runtime_config = RuntimeConfig::new();
        runtime_config.apply(model("test.requires_restart", "old", false));
        runtime_config.apply(model("test.requires_restart", "new", true));

        assert_eq!(
            runtime_config.get("test.requires_restart").as_deref(),
            Some("old")
        );
    }
}
