use crate::config;
use crate::config::auth_runtime::AUTH_COOKIE_SECURE_KEY;
use crate::config::node_mode::NodeRuntimeMode;
use crate::db;
use crate::db::forge_stores::ForgeStores;
use crate::errors::{AsterError, Result};
use crate::storage::DriverRegistry;
use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::time::{SystemClock, TimeSource};
use std::sync::Arc;

pub(super) struct CommonRuntimeParts {
    pub cfg: Arc<crate::config::Config>,
    pub db_handles: aster_forge_db::DbHandles,
    pub forge_stores: ForgeStores,
    pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
    pub driver_registry: Arc<DriverRegistry>,
    pub policy_snapshot: Arc<crate::storage::PolicySnapshot>,
    pub cache: Arc<dyn aster_forge_cache::CacheBackend>,
    pub config_sync: aster_forge_config::ConfigSyncRuntime,
    pub metrics: SharedMetricsRecorder,
}

pub(super) async fn prepare_common(
    mode: NodeRuntimeMode,
    role: crate::runtime::role::ServeRole,
) -> Result<CommonRuntimeParts> {
    let cfg = config::get_config();
    // Configs built in memory bypass the loader, so the runtime entry validates again: every
    // section, then the cross-section rules.
    aster_forge_config::ValidatableConfig::validate(cfg.as_ref())
        .map_err(config::map_forge_config_error)?;
    crate::services::mail::template::validate_template_registry()?;
    // One runtime id per process: the config sync instance, the mail outbox claimant and the
    // owner of every runtime lease and scheduled task claim.
    let instance = RuntimeId::generate();
    // The process's one time source: production reads the system clock.
    let time_source: Arc<dyn TimeSource> = Arc::new(SystemClock);
    let config_sync = aster_forge_config::build_config_sync_runtime_with_runtime_id(
        &cfg.config_sync,
        crate::config::PRODUCT_NAMESPACE,
        instance.to_string(),
    )
    .map_err(|error| {
        // Startup only: the cause (an invalid endpoint, a negative Redis database) is for the
        // operator.
        AsterError::config_error(format!(
            "config sync cannot start: {}",
            error.operator_detail()
        ))
    })?;
    let metrics =
        aster_drive_metrics::create_metrics_recorder(crate::config::metrics::create_provider(
            &cfg.observability,
            mode,
            role,
            config_sync.runtime_id(),
        )?)
        .map_err(|error| AsterError::config_error(error.to_string()))?;
    let mut db_handles = db::connection::open(&cfg.database_config()?, &metrics).await?;
    let initialized = initialize_database_state(
        db_handles.writer(),
        cfg.as_ref(),
        mode,
        instance,
        time_source,
    )
    .await?;
    let connector_registry = Arc::new(initialized.connector_registry);
    if matches!(mode, NodeRuntimeMode::Primary) {
        crate::services::ops::deployment::validate_primary_topology(
            &connector_registry,
            db_handles.writer(),
            cfg.as_ref(),
        )
        .await?;
    }
    db_handles.attach_reader().await?;
    let database = db_handles.writer().clone();

    let driver_registry = Arc::new(DriverRegistry::with_connectors(
        metrics.clone(),
        connector_registry,
    ));
    let policy_snapshot = Arc::new(crate::storage::PolicySnapshot::new());
    driver_registry
        .reload_policy_snapshot(&policy_snapshot, &database)
        .await?;
    match mode {
        NodeRuntimeMode::Primary => {
            driver_registry
                .reload_primary_state(
                    &crate::services::storage_policy::credential::OauthCredentialPersistence {
                        db: database.clone(),
                        audit_logs: initialized.forge_stores.audit_logs.clone(),
                    },
                    cfg.as_ref(),
                )
                .await?
        }
        NodeRuntimeMode::Follower => driver_registry.reload_follower_state(&database).await?,
    }

    let cache = create_runtime_cache(cfg.as_ref(), &metrics).await?;

    Ok(CommonRuntimeParts {
        cfg,
        db_handles,
        audit_writer: Arc::new(aster_forge_audit::AuditWriter::new(
            initialized.forge_stores.audit_logs.clone(),
        )),
        forge_stores: initialized.forge_stores,
        driver_registry,
        policy_snapshot,
        cache,
        config_sync,
        metrics,
    })
}

async fn create_runtime_cache(
    cfg: &crate::config::Config,
    metrics: &SharedMetricsRecorder,
) -> Result<Arc<dyn aster_forge_cache::CacheBackend>> {
    let failure_policy = if cfg.deployment.requires_shared_runtime() {
        aster_forge_cache::CacheBackendFailurePolicy::ReturnError
    } else {
        aster_forge_cache::CacheBackendFailurePolicy::FallbackToMemory
    };

    let cache_metrics = match metrics.forge_recorder().provider() {
        Some(provider) => aster_forge_cache::CacheMetrics::new(Arc::new(
            aster_forge_metrics::CacheClientMetrics::new(&provider)
                .map_err(|error| AsterError::config_error(error.to_string()))?,
        )),
        None => aster_forge_cache::CacheMetrics::disabled(),
    };
    aster_forge_cache::create_cache(&cfg.cache, failure_policy, cache_metrics)
        .await
        .map_err(|error| {
            // Startup only: the operator needs the cause (a refused connection, a TLS
            // requirement), which the error's own text leaves out.
            AsterError::config_error(format!(
                "configured cache backend could not be created: {}",
                aster_forge_utils::error::OperatorDetail::new(&error)
            ))
        })
}

/// The migrated database's Forge stores and the built-in storage connectors.
pub struct InitializedDatabase {
    /// The Forge stores built from the verified migrations.
    pub forge_stores: ForgeStores,
    /// The built-in storage connector registry.
    pub connector_registry: crate::storage::connectors::StorageConnectorRegistry,
}

/// Apply schema migrations and initialize product configuration before opening listeners.
/// Fresh deployments remain in administrator/storage setup instead of creating an implicit storage policy.
/// `instance` is the process's runtime id and `time_source` its one time source, behind the clock
/// every Forge store and every time-sensitive product rule reads.
pub async fn initialize_database_state(
    database: &sea_orm::DatabaseConnection,
    cfg: &crate::config::Config,
    mode: NodeRuntimeMode,
    instance: RuntimeId,
    time_source: Arc<dyn TimeSource>,
) -> Result<InitializedDatabase> {
    // TODO(qiniu-native-0.8.0): remove the one-time V1 online conversion entry
    // after the native Kodo upgrade window closes.
    crate::storage::connectors::qiniu::upgrade::convert(database, cfg).await?;
    let master_key = crate::config::auth_secrets::master_key(
        crate::config::auth_secrets::MasterKeySetting::Master,
        &cfg.auth.master_key,
    )?;
    let forge_stores =
        crate::db::connection::migrate(database, instance, &master_key, time_source).await?;
    let connector_registry = crate::storage::connectors::builtin_storage_connector_registry()?;

    if let Some(sqlite_search) = db::sqlite_search::ensure_sqlite_search_ready(database).await? {
        tracing::info!(
            sqlite_version = %sqlite_search.sqlite_version,
            "SQLite search acceleration ready"
        );
    }

    if matches!(mode, NodeRuntimeMode::Primary) {
        crate::services::storage_policy::policy::ensure_policy_groups_seeded(
            database,
            &forge_stores.system_config,
        )
        .await?;
    }
    // TODO(1.0): legacy MFA and storage credential envelope reseal; remove when every supported
    // upgrade path starts from a release that seals with MasterKey
    crate::services::legacy_envelopes::reseal_on_startup(
        database,
        &cfg.auth,
        mode,
        // Decides which short-lived rows are still in progress; locks nothing.
        forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
    )
    .await?;

    let bootstrap_cookie_secure = (!cfg.auth.bootstrap_insecure_cookies).to_string();
    forge_stores
        .system_config
        .ensure_system_value_if_missing(AUTH_COOKIE_SECURE_KEY, &bootstrap_cookie_secure)
        .await?;
    crate::db::repository::config_repo::ensure_defaults_with_env(
        database,
        &forge_stores.system_config,
        &|name| std::env::var(name).ok(),
    )
    .await?;
    if matches!(mode, NodeRuntimeMode::Follower) {
        handle_optional_follower_bootstrap(
            crate::services::remote::node_enrollment::bootstrap_from_env_if_configured(
                database,
                &|name| std::env::var(name).ok(),
            )
            .await,
        );
    }
    Ok(InitializedDatabase {
        forge_stores,
        connector_registry,
    })
}

fn handle_optional_follower_bootstrap<T>(result: Result<T>) {
    if let Err(error) = result {
        tracing::warn!(
            error = %error,
            master_url_env = crate::services::remote::node_enrollment::BOOTSTRAP_REMOTE_MASTER_URL_ENV,
            token_env = crate::services::remote::node_enrollment::BOOTSTRAP_REMOTE_ENROLLMENT_TOKEN_ENV,
            "follower enrollment bootstrap from environment failed; continuing startup without applying bootstrap env"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_config::ConfigSource;
    use sea_orm::{ActiveModelTrait, EntityTrait};
    use std::net::TcpListener;

    #[test]
    fn optional_follower_bootstrap_success_keeps_startup_flow() {
        handle_optional_follower_bootstrap::<()>(Ok(()));
    }

    #[test]
    fn optional_follower_bootstrap_error_does_not_abort_startup() {
        handle_optional_follower_bootstrap::<()>(Err(AsterError::validation_error(
            "enrollment token has already been completed",
        )));
    }

    #[tokio::test]
    async fn runtime_cache_construction_falls_back_only_for_single_profile() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("cache startup test should reserve a local port");
        let unavailable_endpoint = format!(
            "redis://{}/0",
            listener
                .local_addr()
                .expect("cache startup test should resolve the local port")
        );
        drop(listener);

        let mut config = crate::config::Config::default();
        config.cache.backend = "redis".to_string();
        config.cache.endpoint = unavailable_endpoint.into();

        config.deployment.profile = crate::config::DeploymentProfile::Single;
        let cache = create_runtime_cache(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("single profile should fall back when Redis is unavailable");
        assert_eq!(cache.backend_name(), "memory");
        cache
            .health_check()
            .await
            .expect("single profile memory fallback should be healthy");

        config.deployment.profile = crate::config::DeploymentProfile::Cluster;
        let error = create_runtime_cache(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .map(|_| ())
            .expect_err("cluster profile should require the configured Redis backend");
        let message = error.to_string();
        assert!(message.contains("configured cache backend could not be created"));
        assert!(
            message.contains("the Redis connection could not be established"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn runtime_cache_accepts_a_rediss_endpoint() {
        // The cache's default Redis client compiles rustls: a `rediss://` endpoint gets as far as
        // connecting instead of being refused as TLS this build lacks.
        let listener = TcpListener::bind("127.0.0.1:0")
            .expect("cache startup test should reserve a local port");
        let unavailable_endpoint = format!(
            "rediss://{}/0",
            listener
                .local_addr()
                .expect("cache startup test should resolve the local port")
        );
        drop(listener);
        let mut config = crate::config::Config::default();
        config.cache.backend = "redis".to_string();
        config.cache.endpoint = unavailable_endpoint.into();
        config.deployment.profile = crate::config::DeploymentProfile::Cluster;

        // The TLS check runs before connecting, so reaching the connection proves it passed.
        let error = create_runtime_cache(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .map(|_| ())
            .expect_err("nothing listens on the rediss:// endpoint");
        let message = error.to_string();
        assert!(
            message.contains("the Redis connection could not be established"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn initialize_database_state_keeps_product_setup_storage_agnostic() {
        for profile in [
            crate::config::DeploymentProfile::Single,
            crate::config::DeploymentProfile::Cluster,
        ] {
            let db = crate::db::connection::open(
                &aster_forge_db::DatabaseConfig {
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
            let mut config = crate::config::Config {
                deployment: crate::config::DeploymentConfig {
                    profile,
                    ..Default::default()
                },
                ..Default::default()
            };

            let forge_stores = initialize_database_state(
                &db,
                &config,
                NodeRuntimeMode::Primary,
                aster_forge_utils::id::RuntimeId::generate(),
                std::sync::Arc::new(aster_forge_utils::time::SystemClock),
            )
            .await
            .unwrap()
            .forge_stores;

            assert!(
                crate::db::repository::policy_repo::find_all(&db)
                    .await
                    .unwrap()
                    .is_empty()
            );
            let auth_cookie_secure = forge_stores
                .system_config
                .find(AUTH_COOKIE_SECURE_KEY)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(auth_cookie_secure.value, "false");

            config.auth.bootstrap_insecure_cookies = false;
            initialize_database_state(
                &db,
                &config,
                NodeRuntimeMode::Primary,
                aster_forge_utils::id::RuntimeId::generate(),
                std::sync::Arc::new(aster_forge_utils::time::SystemClock),
            )
            .await
            .unwrap();
            let preserved_auth_cookie_secure = forge_stores
                .system_config
                .find(AUTH_COOKIE_SECURE_KEY)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(preserved_auth_cookie_secure.value, "false");

            let groups = aster_drive_model::entities::storage_policy_group::Entity::find()
                .all(&db)
                .await
                .unwrap();
            assert!(groups.is_empty());

            let obsolete = forge_stores
                .system_config
                .list_all()
                .await
                .unwrap()
                .into_iter()
                .filter(|entry| entry.source == ConfigSource::Custom)
                .count();
            assert_eq!(obsolete, 0);

            let schema = aster_drive_migration::SchemaManager::new(&db);
            for legacy_column in [
                "driver_type",
                "endpoint",
                "bucket",
                "access_key",
                "secret_key",
                "base_path",
                "remote_node_id",
                "remote_storage_target_key",
                "options",
            ] {
                assert!(
                    !schema
                        .has_column("storage_policies", legacy_column)
                        .await
                        .unwrap(),
                    "0.5.1 startup should remove legacy storage policy column {legacy_column}"
                );
            }
            for current_column in ["connector_id", "storage_config"] {
                assert!(
                    schema
                        .has_column("storage_policies", current_column)
                        .await
                        .unwrap(),
                    "0.5.1 startup should retain current storage policy column {current_column}"
                );
            }
            assert!(
                schema
                    .has_table("storage_policy_connector_credentials")
                    .await
                    .unwrap(),
                "0.5.1 startup should retain connector-owned credentials"
            );
            for legacy_table in [
                "storage_policy_credentials",
                "storage_connector_application_configs",
            ] {
                assert!(
                    !schema.has_table(legacy_table).await.unwrap(),
                    "0.5.1 startup should remove legacy credential table {legacy_table}"
                );
            }
            crate::storage::connectors::test_support::insertable_policy(
                crate::storage::connectors::test_support::local_policy("./data/uploads"),
            )
            .insert(&db)
            .await
            .expect("current storage policy entity should match the final schema");
        }
    }

    #[tokio::test]
    async fn initialize_database_state_honors_explicit_secure_cookie_bootstrap() {
        let db = crate::db::connection::open(
            &aster_forge_db::DatabaseConfig {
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
        let config = crate::config::Config {
            auth: crate::config::AuthConfig {
                bootstrap_insecure_cookies: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let forge_stores = initialize_database_state(
            &db,
            &config,
            NodeRuntimeMode::Primary,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .unwrap()
        .forge_stores;

        let auth_cookie_secure = forge_stores
            .system_config
            .find(AUTH_COOKIE_SECURE_KEY)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth_cookie_secure.value, "true");
    }
}
