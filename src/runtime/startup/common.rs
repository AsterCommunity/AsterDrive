use crate::config;
use crate::config::definitions::{CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS};
use crate::config::node_mode::NodeRuntimeMode;
use crate::db;
use crate::errors::{AsterError, Result};
use crate::storage::DriverRegistry;
use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_audit::AuditLogStore;
use aster_forge_auth::accounts::AccountStore;
use aster_forge_config::system::{ConfigSyncRuntime, SystemConfigStore, SystemConfigStoreConfig};
use aster_forge_db::DbHandles;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeReady, ForgeStore as _};
use aster_forge_mail::MailOutboxStore;
use aster_forge_runtime::RuntimeLeaseDbStore;
use aster_forge_tasks::{ScheduledTaskDbStore, TaskQueue, TaskStore};
use std::sync::Arc;

/// The process's Forge stores, each connected from the verified migrations.
pub(super) struct ForgeStores {
    pub clock: Clock,
    pub system_config: SystemConfigStore,
    pub audit_store: AuditLogStore,
    pub account_store: AccountStore,
    pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
    pub mail_outbox_store: MailOutboxStore,
    pub task_queue: TaskQueue,
    pub runtime_lease_store: RuntimeLeaseDbStore,
    pub scheduled_task_store: ScheduledTaskDbStore,
}

pub(super) struct CommonRuntimeParts {
    pub cfg: Arc<crate::config::Config>,
    pub db_handles: DbHandles,
    pub database: sea_orm::DatabaseConnection,
    pub driver_registry: Arc<DriverRegistry>,
    pub policy_snapshot: Arc<crate::storage::PolicySnapshot>,
    pub cache: Arc<dyn aster_forge_cache::CacheBackend>,
    pub config_sync: ConfigSyncRuntime,
    pub metrics: SharedMetricsRecorder,
    pub logging_health: crate::runtime::LoggingHealth,
    pub stores: ForgeStores,
}

pub(super) async fn prepare_common(
    mode: NodeRuntimeMode,
    role: crate::runtime::role::ServeRole,
    logging_health: crate::runtime::LoggingHealth,
) -> Result<CommonRuntimeParts> {
    let cfg = config::get_config();
    // Configs built in memory bypass the loader pipeline, so the runtime entry
    // re-runs the loader's exact sequence: section validation, then the root
    // cross-section check.
    aster_forge_config::ValidatableConfig::validate(cfg.as_ref())
        .map_err(config::map_forge_config_error)?;
    crate::services::mail::template::validate_template_registry()?;
    let config_sync = aster_forge_config::system::build_config_sync_runtime(
        &cfg.config_sync,
        crate::services::ops::config::runtime::CONFIG_RELOAD_NAMESPACE,
        aster_forge_utils::id::RuntimeId::generate(),
    )
    .map_err(crate::services::ops::config::runtime::map_config_core_error)?;
    let metrics =
        aster_drive_metrics::create_metrics_recorder(crate::config::metrics::create_provider(
            &cfg.observability,
            mode,
            role,
            config_sync.runtime_id().as_str(),
        )?)
        .map_err(|error| AsterError::config_error(error.to_string()))?;
    let clock = aster_drive_migration::system_clock();
    let database_config = db::resolve_database_config(&cfg.database)?;
    let context = migration_context(cfg.as_ref(), clock.clone())?;
    let prepared = migrate_and_attach(&database_config, &metrics, context).await?;
    let db_handles = prepared.handles;
    let database = db_handles.writer().clone();
    let stores = connect_forge_stores(&prepared.ready, &db_handles, &config_sync, clock)?;
    let connector_registry = Arc::new(
        initialize_database_state_with(&database, &stores.system_config, cfg.as_ref(), mode)
            .await?,
    );
    if matches!(mode, NodeRuntimeMode::Primary) {
        crate::services::ops::deployment::validate_primary_topology(
            &connector_registry,
            &database,
            cfg.as_ref(),
        )
        .await?;
    }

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
            let persistence =
                crate::services::storage_policy::credential::OauthCredentialPersistence {
                    db: database.clone(),
                    audit_writer: stores.audit_writer.clone(),
                };
            driver_registry
                .reload_primary_state(&persistence, cfg.as_ref())
                .await?
        }
        NodeRuntimeMode::Follower => driver_registry.reload_follower_state(&database).await?,
    }

    let cache = create_runtime_cache(cfg.as_ref(), &metrics).await?;

    Ok(CommonRuntimeParts {
        cfg,
        db_handles,
        database,
        driver_registry,
        policy_snapshot,
        cache,
        config_sync,
        metrics,
        logging_health,
        stores,
    })
}

/// The migrated writer handles and their proof, before the Forge stores attach.
struct PreparedDatabase {
    handles: DbHandles,
    ready: ForgeReady,
}

/// Opens the writer, runs the Forge and product migrations under the migration lock, prints the
/// operator detail of a data refusal to stderr, and attaches the reader.
async fn migrate_and_attach(
    config: &aster_forge_db::DatabaseConfig,
    metrics: &SharedMetricsRecorder,
    context: aster_drive_migration::MigrationContext,
) -> Result<PreparedDatabase> {
    let writer = db::open(config, metrics).await?;
    let ready = match aster_drive_migration::Migrator::run(writer.writer(), context).await {
        Ok(ready) => ready,
        Err(failed) => {
            match failed.kind() {
                aster_forge_db_migration::ForgeMigrationsErrorKind::RefusedData => {
                    tracing::error!(
                        kind = failed.kind().as_str(),
                        error = %failed,
                        "startup migrations refused the data; the rows to fix are on stderr"
                    );
                    eprintln!("{}", failed.operator_detail());
                }
                aster_forge_db_migration::ForgeMigrationsErrorKind::RefusedHistory
                | aster_forge_db_migration::ForgeMigrationsErrorKind::Misconfigured
                | aster_forge_db_migration::ForgeMigrationsErrorKind::Failed => tracing::error!(
                    kind = failed.kind().as_str(),
                    detail = %failed.operator_detail(),
                    "startup migrations failed"
                ),
            }
            if let Err(close) = writer.close().await {
                tracing::warn!(error = %close, "closing the writer after failed migrations failed");
            }
            return Err(migration_error(&failed));
        }
    };
    let handles = writer.attach_reader().await?;
    Ok(PreparedDatabase { handles, ready })
}

fn migration_error(error: &aster_forge_db_migration::ForgeMigrationsError) -> AsterError {
    use aster_forge_db_migration::ForgeMigrationsErrorKind;
    match error.kind() {
        ForgeMigrationsErrorKind::RefusedHistory
        | ForgeMigrationsErrorKind::RefusedData
        | ForgeMigrationsErrorKind::Misconfigured => AsterError::config_error(error.to_string()),
        ForgeMigrationsErrorKind::Failed => AsterError::database_operation(error.to_string()),
    }
}

/// Connects the product's Forge stores from the verified migrations.
fn connect_forge_stores(
    ready: &ForgeReady,
    handles: &DbHandles,
    config_sync: &ConfigSyncRuntime,
    clock: Clock,
) -> Result<ForgeStores> {
    let system_config = SystemConfigStore::connect(
        ready,
        SystemConfigStoreConfig::new(&CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS),
    )
    .map_err(store_not_ready)?;
    let audit_store = AuditLogStore::connect(ready, handles.clone()).map_err(store_not_ready)?;
    let account_store = AccountStore::connect(ready, ()).map_err(store_not_ready)?;
    let runtime_id = config_sync.runtime_id().clone();
    let mail_outbox_store =
        MailOutboxStore::connect(ready, runtime_id.clone()).map_err(store_not_ready)?;
    let task_queue = TaskQueue::new(
        TaskStore::connect(ready, runtime_id).map_err(store_not_ready)?,
        aster_drive_migration::PRODUCT_NAMESPACE,
    );
    let runtime_lease_store = RuntimeLeaseDbStore::connect(ready, ()).map_err(store_not_ready)?;
    let scheduled_task_store = ScheduledTaskDbStore::connect(ready, ()).map_err(store_not_ready)?;
    let audit_writer = Arc::new(aster_forge_audit::AuditWriter::new(audit_store.clone()));
    Ok(ForgeStores {
        clock,
        system_config,
        audit_store,
        account_store,
        audit_writer,
        mail_outbox_store,
        task_queue,
        runtime_lease_store,
        scheduled_task_store,
    })
}

fn store_not_ready(error: aster_forge_db::schema::StoreNotReady) -> AsterError {
    AsterError::internal_error(error.to_string())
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
            AsterError::config_error(format!(
                "configured cache backend could not be created: {error}"
            ))
        })
}

/// The migration run's runtime context: the configured MFA master key (validated as a Forge
/// master key), the legacy MFA key when present for unsealing pre-Forge envelopes, and `clock`.
fn migration_context(
    cfg: &crate::config::Config,
    clock: Clock,
) -> Result<aster_drive_migration::MigrationContext> {
    let master_key = cfg
        .auth
        .envelope_master_key(crate::config::MasterKeySetting::Master)
        .clone();
    Ok(aster_drive_migration::MigrationContext::new(
        master_key,
        cfg.auth.legacy_mfa_secret_key.clone(),
        clock,
    ))
}

/// Applies pending Forge and product migrations, then initializes product configuration before
/// opening listeners. Fresh deployments remain in administrator/storage setup instead of creating
/// an implicit storage policy.
pub async fn initialize_database_state(
    database: &sea_orm::DatabaseConnection,
    cfg: &crate::config::Config,
    mode: NodeRuntimeMode,
) -> Result<crate::storage::connectors::StorageConnectorRegistry> {
    let context = migration_context(cfg, aster_drive_migration::system_clock())?;
    let ready = aster_drive_migration::Migrator::run(database, context)
        .await
        .map_err(|failed| migration_error(&failed))?;
    let system_config = SystemConfigStore::connect(
        &ready,
        SystemConfigStoreConfig::new(&CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS),
    )
    .map_err(store_not_ready)?;
    initialize_database_state_with(database, &system_config, cfg, mode).await
}

/// Initializes the product state once the Forge migration set has already been verified and the
/// system configuration store connected.
async fn initialize_database_state_with(
    database: &sea_orm::DatabaseConnection,
    system_config: &SystemConfigStore,
    cfg: &crate::config::Config,
    mode: NodeRuntimeMode,
) -> Result<crate::storage::connectors::StorageConnectorRegistry> {
    // TODO(qiniu-native-0.8.0): remove the one-time V1 online conversion entry
    // after the native Kodo upgrade window closes.
    crate::storage::connectors::qiniu::upgrade::convert(database, cfg).await?;
    let legacy_mfa_report = crate::services::auth::mfa::legacy::migrate_legacy_mfa_envelopes(
        database,
        cfg.auth
            .envelope_sealer(crate::config::MasterKeySetting::Master),
        cfg.auth.legacy_mfa_secret_key.as_deref(),
    )
    .await?;
    if legacy_mfa_report.migrated > 0 {
        tracing::info!(
            migrated = legacy_mfa_report.migrated,
            "{}",
            legacy_mfa_report.summary()
        );
    }
    let connector_registry = crate::storage::connectors::builtin_storage_connector_registry()?;

    if let Some(sqlite_search) = db::sqlite_search::ensure_sqlite_search_ready(database).await? {
        tracing::info!(
            sqlite_version = %sqlite_search.sqlite_version,
            "SQLite search acceleration ready"
        );
    }

    if matches!(mode, NodeRuntimeMode::Primary) {
        crate::services::storage_policy::policy::ensure_policy_groups_seeded(
            system_config,
            database,
            &aster_drive_migration::system_clock(),
        )
        .await?;
    }

    crate::db::repository::config_repo::ensure_defaults_with_env(
        system_config,
        database,
        &|name| std::env::var(name).ok(),
    )
    .await?;
    if matches!(mode, NodeRuntimeMode::Follower) {
        handle_optional_follower_bootstrap(
            crate::services::remote::node_enrollment::bootstrap_from_env_if_configured(
                database,
                &|name| std::env::var(name).ok(),
                &aster_drive_migration::system_clock(),
            )
            .await,
        );
    }
    Ok(connector_registry)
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
    use aster_forge_config::system::ConfigSource;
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
        assert_eq!(cache.backend_name(), "redis");
        assert_eq!(cache.scope(), aster_forge_cache::CacheScope::Shared);
        cache.set_bytes("fallback", b"value".to_vec(), None).await;
        assert_eq!(
            cache.get_bytes("fallback").await.as_deref(),
            Some(&b"value"[..])
        );
        assert!(matches!(
            cache.health_check().await,
            Err(aster_forge_cache::CacheError::RedisFallbackMode { .. })
        ));

        config.deployment.profile = crate::config::DeploymentProfile::Cluster;
        let error = create_runtime_cache(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .map(|_| ())
            .expect_err("cluster profile should require the configured Redis backend");
        let message = error.to_string();
        assert!(message.contains("configured cache backend could not be created"));
        assert!(message.contains("redis cache endpoint could not be opened"));
    }

    async fn system_config_store(db: &sea_orm::DatabaseConnection) -> SystemConfigStore {
        let ready =
            aster_forge_db::schema::SchemaPreflight::new(db, aster_drive_migration::system_clock())
                .require::<SystemConfigStore>()
                .run()
                .await
                .expect("system config tables should be verified");
        SystemConfigStore::connect(
            &ready,
            SystemConfigStoreConfig::new(&CONFIG_REGISTRY, DEPRECATED_SYSTEM_CONFIG_KEYS),
        )
        .expect("system config store should connect")
    }

    #[tokio::test]
    async fn initialize_database_state_keeps_product_setup_storage_agnostic() {
        for profile in [
            crate::config::DeploymentProfile::Single,
            crate::config::DeploymentProfile::Cluster,
        ] {
            let db = crate::db::connect_with_metrics(
                &crate::config::DatabaseConfig {
                    url: "sqlite::memory:".into(),
                    pool_size: 1,
                    retry_count: 0,
                },
                &aster_drive_metrics::NoopMetrics::arc(),
            )
            .await
            .unwrap();
            let config = crate::config::Config {
                deployment: crate::config::DeploymentConfig {
                    profile,
                    ..Default::default()
                },
                ..Default::default()
            };

            initialize_database_state(&db, &config, NodeRuntimeMode::Primary)
                .await
                .unwrap();
            let store = system_config_store(&db).await;

            assert!(
                crate::db::repository::policy_repo::find_all(&db)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                store.find("auth_cookie_secure").await.unwrap().is_none(),
                "startup must not seed the removed auth_cookie_secure setting"
            );

            let groups = aster_drive_model::entities::storage_policy_group::Entity::find()
                .all(&db)
                .await
                .unwrap();
            assert!(groups.is_empty());

            let obsolete = store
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
    async fn initialize_database_state_removes_legacy_auth_cookie_secure_row() {
        use sea_orm::{ConnectionTrait as _, Statement};
        let db = crate::db::connect_with_metrics(
            &crate::config::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .unwrap();
        let config = crate::config::Config::default();
        initialize_database_state(&db, &config, NodeRuntimeMode::Primary)
            .await
            .unwrap();

        let store = system_config_store(&db).await;
        let updated_at = store
            .find(crate::config::auth_runtime::AUTH_ALLOW_USER_REGISTRATION_KEY)
            .await
            .unwrap()
            .expect("a seeded config row should exist")
            .updated_at;
        db.execute_raw(Statement::from_sql_and_values(
            db.get_database_backend(),
            "INSERT INTO aster_forge_system_config (key, value, category, description, updated_at) VALUES (?, ?, ?, ?, ?)",
            [
                "auth_cookie_secure".into(),
                "true".into(),
                "auth".into(),
                "legacy secure share cookie setting".into(),
                updated_at.into(),
            ],
        ))
        .await
        .expect("legacy auth_cookie_secure row should insert");

        let runtime_config = crate::config::RuntimeConfig::new();
        runtime_config
            .reload(&store)
            .await
            .expect("runtime config load should tolerate the legacy row");
        assert!(
            CONFIG_REGISTRY.get("auth_cookie_secure").is_none(),
            "the legacy setting must not remain in the registry"
        );

        initialize_database_state(&db, &config, NodeRuntimeMode::Primary)
            .await
            .unwrap();
        assert!(
            store.find("auth_cookie_secure").await.unwrap().is_none(),
            "startup must delete the legacy auth_cookie_secure row"
        );
        runtime_config.reload(&store).await.unwrap();
        assert!(runtime_config.get("auth_cookie_secure").is_none());
    }
}
