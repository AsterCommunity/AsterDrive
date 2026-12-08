//! 配置子模块：`runtime_config`。

use aster_forge_config::{SyncConfigSnapshot, SyncRuntimeConfig};
use parking_lot::RwLock;

use crate::config::audit::{self, AuditLogRuntimeSettings};
use crate::config::avatar_render::AvatarRenderRuntime;
use crate::errors::Result;
use crate::services::auth::credentials::CredentialVerifiers;
use aster_forge_auth::{LoginBackoff, PasswordHashRuntime};
use aster_forge_config::SystemConfigEntry;

/// Shared runtime configuration state for a running process.
///
/// Holds the system_config snapshot plus instance-owned resources (refresh
/// coordination, password hashing, avatar rendering) that survive
/// configuration reloads.
pub struct RuntimeConfig {
    // Instance-owned resource shared by requests and preserved across configuration reloads.
    refresh_coordinator: aster_forge_auth::RefreshCoordinator,
    snapshot: SyncRuntimeConfig<SystemConfigEntry>,
    audit_log_settings: RwLock<AuditLogRuntimeSettings>,
    password_hash_runtime: PasswordHashRuntime,
    login_backoff: LoginBackoff,
    credential_verifiers: tokio::sync::OnceCell<CredentialVerifiers>,
    avatar_render_runtime: AvatarRenderRuntime,
}

impl RuntimeConfig {
    /// Creates an empty runtime config with default instance resources and the login backoff
    /// disabled.
    pub fn new() -> Self {
        Self {
            refresh_coordinator: aster_forge_auth::RefreshCoordinator::default(),
            snapshot: SyncRuntimeConfig::new(),
            audit_log_settings: RwLock::new(AuditLogRuntimeSettings::default()),
            password_hash_runtime: PasswordHashRuntime::default(),
            login_backoff: LoginBackoff::disabled(),
            credential_verifiers: tokio::sync::OnceCell::new(),
            avatar_render_runtime: AvatarRenderRuntime::default(),
        }
    }

    /// Like [`RuntimeConfig::new`], but caps concurrent password hashing at
    /// `max_concurrency` and counts failed password checks in `login_backoff`.
    pub fn with_password_hash_max_concurrency(
        max_concurrency: usize,
        login_backoff: LoginBackoff,
    ) -> Result<Self> {
        Self::with_password_hash_policy(
            max_concurrency,
            aster_forge_crypto::PasswordHashPolicy::default(),
            login_backoff,
        )
    }

    /// Like [`RuntimeConfig::with_password_hash_max_concurrency`], but also
    /// pins the Argon2 password hashing policy used for verification.
    pub fn with_password_hash_policy(
        max_concurrency: usize,
        policy: aster_forge_crypto::PasswordHashPolicy,
        login_backoff: LoginBackoff,
    ) -> Result<Self> {
        Ok(Self {
            refresh_coordinator: aster_forge_auth::RefreshCoordinator::default(),
            snapshot: SyncRuntimeConfig::new(),
            audit_log_settings: RwLock::new(AuditLogRuntimeSettings::default()),
            password_hash_runtime: PasswordHashRuntime::with_policy(max_concurrency, policy)?,
            login_backoff,
            credential_verifiers: tokio::sync::OnceCell::new(),
            avatar_render_runtime: AvatarRenderRuntime::default(),
        })
    }

    /// Returns the bounded instance resource; reload preserves locks and shutdown state.
    pub fn refresh_coordinator(&self) -> &aster_forge_auth::RefreshCoordinator {
        &self.refresh_coordinator
    }

    /// Reloads the snapshot from the system config store, rebuilding the
    /// precompiled audit scope. Existing keys not present in the database are
    /// dropped; instance-owned resources are untouched.
    pub async fn reload(&self, store: &aster_forge_config::SystemConfigStore) -> Result<()> {
        let configs = store.list_all().await?;
        let next_snapshot = SyncConfigSnapshot::from_configs(configs.clone());
        let audit_log_settings = build_audit_log_settings(&next_snapshot);
        self.snapshot.replace(configs);
        *self.audit_log_settings.write() = audit_log_settings;
        Ok(())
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
    /// precompiled scope rebuilt on audit config changes.
    pub fn should_record_audit_action(
        &self,
        action: aster_drive_model::types::AuditAction,
    ) -> bool {
        self.audit_log_settings.read().should_record(action)
    }

    /// Bounded Argon2 hashing runtime shared by all verification requests.
    pub fn password_hash_runtime(&self) -> &PasswordHashRuntime {
        &self.password_hash_runtime
    }

    /// The credential verifiers every local password check goes through, built on first use
    /// (startup builds them, so a failure refuses startup).
    ///
    /// # Errors
    /// An internal error when a verifier's dummy password cannot be hashed.
    pub(crate) async fn credential_verifiers(&self) -> Result<&CredentialVerifiers> {
        self.credential_verifiers
            .get_or_try_init(|| {
                CredentialVerifiers::new(&self.password_hash_runtime, self.login_backoff.clone())
            })
            .await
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
    /// snapshot; audit keys additionally rebuild the precompiled audit scope.
    pub fn apply(&self, config: SystemConfigEntry) {
        let is_audit_runtime_key = audit::is_audit_runtime_key(&config.key);
        let changed = self.snapshot.apply(config).is_some();
        if changed && is_audit_runtime_key {
            *self.audit_log_settings.write() = build_audit_log_settings(&self.snapshot.snapshot());
        }
    }

    /// Removes `key` from the snapshot, hiding it from all readers; audit
    /// keys additionally rebuild the precompiled audit scope.
    pub fn remove(&self, key: &str) {
        let removed = self.snapshot.remove(key).is_some();
        if removed && audit::is_audit_runtime_key(key) {
            *self.audit_log_settings.write() = build_audit_log_settings(&self.snapshot.snapshot());
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::new()
    }
}

fn build_audit_log_settings(
    snapshot: &SyncConfigSnapshot<SystemConfigEntry>,
) -> AuditLogRuntimeSettings {
    let enabled = snapshot.get(audit::AUDIT_LOG_ENABLED_KEY);
    let actions = snapshot.get(audit::AUDIT_LOG_RECORDED_ACTIONS_KEY);
    AuditLogRuntimeSettings::from_raw_values(enabled, actions)
}

#[cfg(test)]
mod tests {
    use super::RuntimeConfig;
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
            &aster_forge_crypto::MasterKey::generate(),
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
