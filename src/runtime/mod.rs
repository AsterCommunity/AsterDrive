//! 运行时模块导出。

pub mod assembly;
mod audit_recovery;
pub mod components;
pub mod follower_health;
pub mod role;
pub mod shutdown;
pub mod startup;
pub mod tasks;
#[cfg(test)]
pub(crate) mod test_logs;

use crate::config::{Config, RuntimeConfig};
use crate::services::auth::kernel::AccountKernel;
use crate::services::events::storage_change::StorageChangeBus;
use crate::storage::{DriverRegistry, PolicySnapshot, remote_protocol::RemoteProtocolRuntime};
use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_auth::accounts::AccountStore;
use aster_forge_db::DbHandles;
use aster_forge_db::clock::Clock;
use aster_forge_mail::MailSender;
use sea_orm::DatabaseConnection;
use std::sync::{Arc, Mutex};

/// Process-owned audit writer health checkpoint, shared across diagnostics runs.
pub type AuditHealthCheckpoint = Arc<Mutex<aster_forge_audit::AuditWriterCheckpoint>>;

/// Shared application state for a primary node process; cheap to clone and
/// shared by all HTTP workers and background services.
#[derive(Clone)]
pub struct PrimaryAppState {
    /// Writer/reader database handles; writes go through the writer handle.
    pub db_handles: DbHandles,
    /// Process clock shared with every Forge store; reads time after the lock.
    pub clock: Clock,
    /// Buffered audit writer that persists audit events outside request paths.
    pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
    /// Forge-owned audit log store; reads and atomic audit writes go through it.
    pub audit_store: aster_forge_audit::AuditLogStore,
    /// Forge-owned account store; account identity reads go through it.
    pub account_store: AccountStore,
    /// The process's shared account kernel (sessions, verifier, MFA, flows, external sign-in).
    pub account_kernel: Arc<AccountKernel>,
    /// Health checkpoint advanced by each diagnostics audit-writer probe.
    pub audit_health_checkpoint: AuditHealthCheckpoint,
    /// Forge-owned system configuration store.
    pub system_config: aster_forge_config::system::SystemConfigStore,
    /// Forge-owned runtime lease store for singleton leaders.
    pub runtime_lease_store: aster_forge_runtime::RuntimeLeaseDbStore,
    /// Forge-owned scheduled task catalog store.
    pub scheduled_task_store: aster_forge_tasks::ScheduledTaskDbStore,
    /// Forge-owned mail outbox store.
    pub mail_outbox_store: aster_forge_mail::MailOutboxStore,
    /// Forge-owned mail outbox dispatcher.
    pub mail_outbox: crate::services::mail::outbox::MailOutbox,
    /// Forge's task queue over the product namespace: enqueues, finds, retries and cancels.
    pub task_queue: aster_forge_tasks::TaskQueue,
    /// Registered storage connectors used to resolve and build storage drivers.
    pub driver_registry: Arc<DriverRegistry>,
    /// Hot-reloadable runtime configuration, distinct from the static file config.
    pub runtime_config: Arc<RuntimeConfig>,
    /// Snapshot of current storage policies used for quota and policy checks.
    pub policy_snapshot: Arc<PolicySnapshot>,
    /// Static configuration loaded at startup.
    pub config: Arc<Config>,
    /// Rebuildable cache projection; never authoritative for permissions or quotas.
    pub cache: Arc<dyn aster_forge_cache::CacheBackend>,
    /// Cross-instance config synchronization runtime.
    pub config_sync: aster_forge_config::system::ConfigSyncRuntime,
    /// Shared metrics recorder for request and service instrumentation.
    pub metrics: SharedMetricsRecorder,
    /// Outbound mail sender; implementations decide actual delivery transport.
    pub mail_sender: Arc<dyn MailSender>,
    /// Local storage-change broadcast with an optional cross-instance transport.
    pub storage_change_bus: StorageChangeBus,
    /// Admission registry enforcing per-account and per-instance limits for
    /// storage event streams.
    pub storage_event_streams: crate::services::events::storage_streams::StorageEventStreams,
    /// Remote storage protocol runtime, including reverse tunnel state.
    pub remote_protocol: Arc<RemoteProtocolRuntime>,
}

/// Shared application state for a follower node process; cheap to clone and
/// shared by all HTTP workers.
#[derive(Clone)]
pub struct FollowerAppState {
    /// Process-local evidence of recent control-plane communication with the primary.
    pub binding_health: Arc<follower_health::FollowerBindingHealth>,
    /// Writer/reader database handles; writes go through the writer handle.
    pub db_handles: DbHandles,
    /// Process clock shared with every Forge store; reads time after the lock.
    pub clock: Clock,
    /// Buffered audit writer that persists audit events outside request paths.
    pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
    /// Forge-owned audit log store; reads and atomic audit writes go through it.
    pub audit_store: aster_forge_audit::AuditLogStore,
    /// Forge-owned account store; account identity reads go through it.
    pub account_store: AccountStore,
    /// The process's shared account kernel (mirrors a primary's).
    pub account_kernel: Arc<AccountKernel>,
    /// Health checkpoint advanced by each diagnostics audit-writer probe.
    pub audit_health_checkpoint: AuditHealthCheckpoint,
    /// Forge-owned system configuration store.
    pub system_config: aster_forge_config::system::SystemConfigStore,
    /// Forge-owned runtime lease store for singleton leaders.
    pub runtime_lease_store: aster_forge_runtime::RuntimeLeaseDbStore,
    /// Forge-owned scheduled task catalog store.
    pub scheduled_task_store: aster_forge_tasks::ScheduledTaskDbStore,
    /// Registered storage connectors used to resolve and build storage drivers.
    pub driver_registry: Arc<DriverRegistry>,
    /// Hot-reloadable runtime configuration, distinct from the static file config.
    pub runtime_config: Arc<RuntimeConfig>,
    /// Snapshot of current storage policies used for quota and policy checks.
    pub policy_snapshot: Arc<PolicySnapshot>,
    /// Static configuration loaded at startup.
    pub config: Arc<Config>,
    /// Rebuildable cache projection; never authoritative for permissions or quotas.
    pub cache: Arc<dyn aster_forge_cache::CacheBackend>,
    /// Cross-instance config synchronization runtime.
    pub config_sync: aster_forge_config::system::ConfigSyncRuntime,
    /// Shared metrics recorder for request and service instrumentation.
    pub metrics: SharedMetricsRecorder,
}

/// Runtime dependencies required by storage connector configuration workflows.
///
/// This boundary is limited to persistence, connector lookup, and the two
/// configuration views needed to construct or reload a connector. Connector
/// workflows must not inherit reader projections, cache, metrics, or unrelated
/// product services from the concrete application state.
pub trait StorageConnectorRuntimeState {
    /// Database connection used for transactional writes and read-after-write reads.
    fn writer_db(&self) -> &DatabaseConnection;

    /// Registry for looking up and building storage connectors.
    fn driver_registry(&self) -> &Arc<DriverRegistry>;

    /// Hot-reloadable runtime configuration.
    fn runtime_config(&self) -> &Arc<RuntimeConfig>;

    /// Static startup configuration.
    fn config(&self) -> &Arc<Config>;
}

/// Product runtime dependencies shared by primary and follower nodes.
///
/// Storage connector workflows should prefer StorageConnectorRuntimeState;
/// this broader contract is for use cases that also need read projections or
/// other product-wide runtime services.
pub trait SharedRuntimeState: StorageConnectorRuntimeState {
    /// Buffered audit writer for emitting audit events.
    fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter>;

    /// Forge-owned audit log store.
    fn audit_store(&self) -> &aster_forge_audit::AuditLogStore;

    /// Forge-owned account store.
    fn account_store(&self) -> &AccountStore;

    /// The process's shared account kernel.
    fn account_kernel(&self) -> &AccountKernel;

    /// Health checkpoint of the audit writer's diagnostics probe.
    fn audit_health_checkpoint(&self) -> &AuditHealthCheckpoint;

    /// Process clock shared by the Forge stores.
    fn clock(&self) -> &Clock;

    /// Forge-owned system configuration store.
    fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore;

    /// Database connection for reads that tolerate stale data. By contract it may observe a
    /// state older than the latest commit (AsterForge read/write handle contract), even though
    /// today it is the writer pool or a SQLite `query_only` pool. Reads that must see the latest
    /// commit use [`StorageConnectorRuntimeState::writer_db`].
    fn reader_db(&self) -> &DatabaseConnection;

    /// Snapshot of current storage policies.
    fn policy_snapshot(&self) -> &Arc<PolicySnapshot>;

    /// Rebuildable cache projection.
    fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend>;

    /// Cross-instance config synchronization runtime.
    fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime;

    /// Shared metrics recorder.
    fn metrics(&self) -> &SharedMetricsRecorder;
    /// Wakeup signal of the hosted mail outbox dispatcher; `None` without one.
    fn mail_wakeup(&self) -> Option<&aster_forge_tasks::TaskWakeup> {
        None
    }
}

/// Runtime contract for mail-sending workflows.
pub trait MailRuntimeState: SharedRuntimeState {
    /// Outbound mail sender for product mail workflows.
    fn mail_sender(&self) -> &Arc<dyn MailSender>;

    /// Forge-owned mail outbox store.
    fn mail_outbox_store(&self) -> &aster_forge_mail::MailOutboxStore;
}

/// Runtime contract for workflows that publish storage change events.
pub trait StorageChangeRuntimeState: SharedRuntimeState {
    /// Broadcast bus that fans storage changes out to subscribers.
    fn storage_change_bus(&self) -> &StorageChangeBus;
}

/// Runtime contract for remote node protocol workflows.
pub trait RemoteProtocolRuntimeState: SharedRuntimeState {
    /// Runtime backing remote storage protocol traffic, including reverse tunnels.
    fn remote_protocol(&self) -> &Arc<RemoteProtocolRuntime>;
}

/// Runtime contract for background task execution workflows.
pub trait TaskRuntimeState: SharedRuntimeState {
    /// Forge's task queue over the product namespace.
    fn task_queue(&self) -> &aster_forge_tasks::TaskQueue;

    /// Forge-owned scheduled task catalog store.
    fn scheduled_task_store(&self) -> &aster_forge_tasks::ScheduledTaskDbStore;
}

/// Runtime contract for follower node workflows.
pub trait FollowerRuntimeState: SharedRuntimeState {
    /// Process-local evidence of recent primary control-plane communication.
    fn binding_health(&self) -> &follower_health::FollowerBindingHealth;
}

impl PrimaryAppState {
    /// Creates the remote protocol runtime handed to the driver registry;
    /// one instance per process.
    pub fn new_remote_protocol() -> Arc<RemoteProtocolRuntime> {
        Arc::new(RemoteProtocolRuntime::new())
    }

    /// Whether SQLite storage is configured with separate reader/writer handles.
    pub fn sqlite_read_write_split(&self) -> bool {
        self.db_handles.is_sqlite_read_write_split()
    }

    /// Database connection for transactional writes and read-after-write reads.
    pub fn writer_db(&self) -> &DatabaseConnection {
        self.db_handles.writer()
    }

    /// Forge-owned runtime lease store.
    pub fn runtime_lease_store(&self) -> &aster_forge_runtime::RuntimeLeaseDbStore {
        &self.runtime_lease_store
    }

    /// Forge-owned scheduled task catalog store.
    pub fn scheduled_task_store(&self) -> &aster_forge_tasks::ScheduledTaskDbStore {
        &self.scheduled_task_store
    }

    /// Forge-owned mail outbox dispatcher.
    pub fn mail_outbox(&self) -> &crate::services::mail::outbox::MailOutbox {
        &self.mail_outbox
    }

    /// Forge's task queue over the product namespace.
    pub fn task_queue(&self) -> &aster_forge_tasks::TaskQueue {
        &self.task_queue
    }

    /// Forge-owned audit log store.
    pub fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
        &self.audit_store
    }

    /// Forge-owned account store.
    pub fn account_store(&self) -> &AccountStore {
        &self.account_store
    }

    /// The process's shared account kernel.
    pub fn account_kernel(&self) -> &AccountKernel {
        self.account_kernel.as_ref()
    }

    /// Replaces the account hooks' runtime handles with ones captured from
    /// this assembled state.
    pub(crate) fn bind_account_runtime(&self) {
        self.account_kernel.install_hooks_runtime(
            crate::services::auth::account_runtime::AccountRuntimeHooks::from_primary_state(self),
        );
    }

    /// Forge-owned system configuration store.
    pub fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
        &self.system_config
    }

    /// Forge-owned mail outbox store.
    pub fn mail_outbox_store(&self) -> &aster_forge_mail::MailOutboxStore {
        &self.mail_outbox_store
    }

    /// Process clock shared with the Forge stores.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Registry for looking up and building storage connectors.
    pub fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.driver_registry
    }

    /// Hot-reloadable runtime configuration.
    pub fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.runtime_config
    }

    /// Static startup configuration.
    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// Cross-instance config synchronization runtime.
    pub fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }

    /// Projects this primary state into follower-shaped state sharing the same
    /// dependencies; follower-only fields (e.g. binding health) start empty.
    pub fn follower_view(&self) -> FollowerAppState {
        FollowerAppState::from(self)
    }
}

impl From<&PrimaryAppState> for FollowerAppState {
    fn from(state: &PrimaryAppState) -> Self {
        Self {
            binding_health: Arc::default(),
            db_handles: state.db_handles.clone(),
            clock: state.clock.clone(),
            audit_writer: state.audit_writer.clone(),
            audit_store: state.audit_store.clone(),
            account_store: state.account_store.clone(),
            account_kernel: state.account_kernel.clone(),
            audit_health_checkpoint: state.audit_health_checkpoint.clone(),
            system_config: state.system_config.clone(),
            runtime_lease_store: state.runtime_lease_store.clone(),
            scheduled_task_store: state.scheduled_task_store.clone(),
            driver_registry: state.driver_registry.clone(),
            runtime_config: state.runtime_config.clone(),
            policy_snapshot: state.policy_snapshot.clone(),
            config: state.config.clone(),
            cache: state.cache.clone(),
            config_sync: state.config_sync.clone(),
            metrics: state.metrics.clone(),
        }
    }
}

impl FollowerAppState {
    /// Whether SQLite storage is configured with separate reader/writer handles.
    pub fn sqlite_read_write_split(&self) -> bool {
        self.db_handles.is_sqlite_read_write_split()
    }

    /// Database connection for transactional writes and read-after-write reads.
    pub fn writer_db(&self) -> &DatabaseConnection {
        self.db_handles.writer()
    }

    /// Registry for looking up and building storage connectors.
    pub fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.driver_registry
    }

    /// Hot-reloadable runtime configuration.
    pub fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.runtime_config
    }

    /// Static startup configuration.
    pub fn config(&self) -> &Arc<Config> {
        &self.config
    }

    /// Cross-instance config synchronization runtime.
    pub fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }
}

impl StorageConnectorRuntimeState for PrimaryAppState {
    fn writer_db(&self) -> &DatabaseConnection {
        self.db_handles.writer()
    }

    fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.driver_registry
    }

    fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.runtime_config
    }

    fn config(&self) -> &Arc<Config> {
        &self.config
    }
}

impl SharedRuntimeState for PrimaryAppState {
    fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter> {
        &self.audit_writer
    }

    fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
        &self.audit_store
    }

    fn account_store(&self) -> &AccountStore {
        &self.account_store
    }

    fn account_kernel(&self) -> &AccountKernel {
        self.account_kernel
            .refresh_flow_policy(&self.runtime_config);
        self.account_kernel.as_ref()
    }

    fn audit_health_checkpoint(&self) -> &AuditHealthCheckpoint {
        &self.audit_health_checkpoint
    }

    fn clock(&self) -> &Clock {
        &self.clock
    }

    fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
        &self.system_config
    }

    fn reader_db(&self) -> &DatabaseConnection {
        self.db_handles.reader()
    }

    fn policy_snapshot(&self) -> &Arc<PolicySnapshot> {
        &self.policy_snapshot
    }

    fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend> {
        &self.cache
    }

    fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }

    fn metrics(&self) -> &SharedMetricsRecorder {
        &self.metrics
    }
    fn mail_wakeup(&self) -> Option<&aster_forge_tasks::TaskWakeup> {
        Some(self.mail_outbox.wakeup())
    }
}

impl MailRuntimeState for PrimaryAppState {
    fn mail_sender(&self) -> &Arc<dyn MailSender> {
        &self.mail_sender
    }

    fn mail_outbox_store(&self) -> &aster_forge_mail::MailOutboxStore {
        &self.mail_outbox_store
    }
}

impl StorageChangeRuntimeState for PrimaryAppState {
    fn storage_change_bus(&self) -> &StorageChangeBus {
        &self.storage_change_bus
    }
}

impl RemoteProtocolRuntimeState for PrimaryAppState {
    fn remote_protocol(&self) -> &Arc<RemoteProtocolRuntime> {
        &self.remote_protocol
    }
}

impl TaskRuntimeState for PrimaryAppState {
    fn task_queue(&self) -> &aster_forge_tasks::TaskQueue {
        &self.task_queue
    }

    fn scheduled_task_store(&self) -> &aster_forge_tasks::ScheduledTaskDbStore {
        &self.scheduled_task_store
    }
}

impl StorageConnectorRuntimeState for FollowerAppState {
    fn writer_db(&self) -> &DatabaseConnection {
        self.db_handles.writer()
    }

    fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.driver_registry
    }

    fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.runtime_config
    }

    fn config(&self) -> &Arc<Config> {
        &self.config
    }
}

impl SharedRuntimeState for FollowerAppState {
    fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter> {
        &self.audit_writer
    }

    fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
        &self.audit_store
    }

    fn account_store(&self) -> &AccountStore {
        &self.account_store
    }

    fn account_kernel(&self) -> &AccountKernel {
        self.account_kernel
            .refresh_flow_policy(&self.runtime_config);
        self.account_kernel.as_ref()
    }

    fn audit_health_checkpoint(&self) -> &AuditHealthCheckpoint {
        &self.audit_health_checkpoint
    }

    fn clock(&self) -> &Clock {
        &self.clock
    }

    fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
        &self.system_config
    }

    fn reader_db(&self) -> &DatabaseConnection {
        self.db_handles.reader()
    }

    fn policy_snapshot(&self) -> &Arc<PolicySnapshot> {
        &self.policy_snapshot
    }

    fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend> {
        &self.cache
    }

    fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
        &self.config_sync
    }

    fn metrics(&self) -> &SharedMetricsRecorder {
        &self.metrics
    }
}

impl FollowerRuntimeState for FollowerAppState {
    fn binding_health(&self) -> &follower_health::FollowerBindingHealth {
        &self.binding_health
    }
}

#[cfg(any(test, feature = "test-support"))]
fn runtime_test_clock() -> aster_forge_db::clock::Clock {
    aster_drive_migration::system_clock()
}

/// Forge stores and runtime state fixtures for unit and integration tests.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(
    not(test),
    expect(
        clippy::expect_used,
        clippy::panic,
        reason = "test-support fixtures are only compiled for tests; the feature is never enabled in a production build"
    )
)]
pub mod test_support {
    use super::{
        AccountStore, AuditHealthCheckpoint, SharedRuntimeState, StorageConnectorRuntimeState,
    };
    use crate::config::{Config, RuntimeConfig};
    use crate::services::auth::kernel::AccountKernel;
    use crate::services::mail::outbox::{OutboxMailHandler, OutboxMailHandlerParts, mail_outbox};
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use aster_drive_metrics::SharedMetricsRecorder;
    use aster_forge_cache::CacheConfig;
    use aster_forge_db::clock::Clock;
    use aster_forge_db::schema::{ForgeStore as _, SchemaPreflight};
    use aster_forge_db::{DatabaseConfig, DbHandles};
    use aster_forge_mail::MailOutboxStore;
    use aster_forge_mail::testing::MemoryMailSender;
    use aster_forge_utils::id::RuntimeId;
    use sea_orm::{DatabaseConnection, IntoActiveModel as _};
    use std::sync::{Arc, Mutex};

    use super::runtime_test_clock;

    /// Opens one migrated SQLite in-memory database through the same writer path production
    /// uses, for tests that need a state with real Forge stores.
    pub async fn open_migrated_database() -> DatabaseConnection {
        let writer = crate::db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("test database should open");
        aster_drive_migration::Migrator::run(
            writer.writer(),
            aster_drive_migration::MigrationContext::without_mfa_key(runtime_test_clock()),
        )
        .await
        .expect("test database migrations should succeed");
        writer.writer().clone()
    }

    /// A complete primary state over a migrated in-memory SQLite database, for runtime tests.
    pub async fn primary_state() -> super::PrimaryAppState {
        let db = open_migrated_database().await;
        let forge = TestForgeStores::connect(&db).await;
        let cache = aster_forge_cache::create_cache(
            &CacheConfig::default(),
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("the test memory cache should build");
        let runtime_config = Arc::new(RuntimeConfig::new());
        let config = Arc::new(Config::default());
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );
        let mail_sender = MemoryMailSender::default().sender();
        let mail_outbox = mail_outbox(
            forge.mail_outbox_store.clone(),
            OutboxMailHandler::new(OutboxMailHandlerParts {
                runtime_config: runtime_config.clone(),
                mail_sender: mail_sender.clone(),
                audit_writer: forge.audit_writer.clone(),
            }),
        );
        let config_sync = aster_forge_config::system::ConfigSyncRuntime::disabled(
            aster_drive_migration::PRODUCT_NAMESPACE,
            RuntimeId::generate(),
        );
        let driver_registry =
            Arc::new(DriverRegistry::noop().expect("built-in storage connector registry"));
        let policy_snapshot = Arc::new(PolicySnapshot::new());
        let metrics = aster_drive_metrics::NoopMetrics::arc();
        let hooks_runtime = crate::services::auth::account_runtime::AccountRuntimeHooks {
            writer: db.clone(),
            driver_registry: Arc::clone(&driver_registry),
            runtime_config: runtime_config.clone(),
            config: config.clone(),
            audit_writer: forge.audit_writer.clone(),
            audit_store: forge.audit_store.clone(),
            account_store: forge.account_store.clone(),
            task_queue: forge.task_queue.clone(),
            audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
            clock: forge.clock.clone(),
            system_config: forge.system_config.clone(),
            policy_snapshot: Arc::clone(&policy_snapshot),
            cache: cache.clone(),
            config_sync: config_sync.clone(),
            metrics: metrics.clone(),
            storage_change_bus: storage_change_bus.clone(),
        };
        let (account_kernel, flow_worker) = crate::services::auth::kernel::AccountKernel::connect(
            crate::services::auth::kernel::AccountKernelInputs {
                db: &db,
                runtime_config: runtime_config.clone(),
                config: config.as_ref(),
                cache: cache.clone(),
                audit_store: &forge.audit_store,
                mail_wakeup: mail_outbox.wakeup().clone(),
                tasks: forge.task_queue.clone(),
                runtime_id: config_sync.runtime_id().clone(),
                clock: forge.clock.clone(),
                time_source: forge.clock.time_source(),
                rate_limiter: None,
                hooks_runtime,
            },
        )
        .await
        .expect("the test account kernel should connect");
        tokio::spawn(flow_worker.run(std::future::pending::<()>()));
        let state = super::PrimaryAppState {
            db_handles: DbHandles::single(db),
            clock: forge.clock.clone(),
            audit_writer: forge.audit_writer.clone(),
            audit_store: forge.audit_store.clone(),
            account_store: forge.account_store.clone(),
            account_kernel,
            audit_health_checkpoint: forge.audit_health_checkpoint.clone(),
            system_config: forge.system_config.clone(),
            runtime_lease_store: forge.runtime_lease_store.clone(),
            scheduled_task_store: forge.scheduled_task_store.clone(),
            mail_outbox_store: forge.mail_outbox_store.clone(),
            mail_outbox,
            task_queue: forge.task_queue.clone(),
            driver_registry,
            runtime_config,
            policy_snapshot,
            config,
            cache,
            config_sync,
            metrics,
            mail_sender,
            storage_change_bus,
            storage_event_streams: Default::default(),
            remote_protocol: super::PrimaryAppState::new_remote_protocol(),
        };
        state
            .driver_registry
            .set_remote_protocol(state.remote_protocol.clone());
        state
    }

    /// Forge stores connected from a verified ready proof over `db`; tests build the runtime
    /// state around real stores instead of doubles.
    pub struct TestForgeStores {
        /// Forge's audit log store over the test database.
        pub audit_store: aster_forge_audit::AuditLogStore,
        /// Forge's account store over the test database.
        pub account_store: AccountStore,
        /// The audit writer the runtime state carries, started for the test.
        pub audit_writer: Arc<aster_forge_audit::AuditWriter>,
        /// Health checkpoint of the test audit writer.
        pub audit_health_checkpoint: AuditHealthCheckpoint,
        /// Forge's system configuration store over the product registry.
        pub system_config: aster_forge_config::system::SystemConfigStore,
        /// Forge's runtime lease store.
        pub runtime_lease_store: aster_forge_runtime::RuntimeLeaseDbStore,
        /// Forge's scheduled task catalog store.
        pub scheduled_task_store: aster_forge_tasks::ScheduledTaskDbStore,
        /// Forge's mail outbox store.
        pub mail_outbox_store: MailOutboxStore,
        /// The product task queue over the test task store.
        pub task_queue: aster_forge_tasks::TaskQueue,
        /// The process clock the Forge stores read.
        pub clock: Clock,
    }

    impl TestForgeStores {
        /// Builds the shared account kernel over this test Forge store set.
        ///
        /// The hooks' runtime initially carries placeholder storage handles; a
        /// fixture that exercises account administration or purge binds its
        /// assembled [`super::PrimaryAppState`] with `bind_account_runtime`.
        pub async fn account_kernel(
            &self,
            db: &DatabaseConnection,
            runtime_config: Arc<RuntimeConfig>,
            config: impl Into<Arc<Config>>,
            cache: Arc<dyn aster_forge_cache::CacheBackend>,
            mail_outbox: &crate::services::mail::outbox::MailOutbox,
        ) -> Arc<AccountKernel> {
            let config = config.into();
            let runtime_id = RuntimeId::generate();
            let config_sync = aster_forge_config::system::ConfigSyncRuntime::disabled(
                aster_drive_migration::PRODUCT_NAMESPACE,
                runtime_id.clone(),
            );
            let hooks_runtime = crate::services::auth::account_runtime::AccountRuntimeHooks {
                writer: db.clone(),
                driver_registry: Arc::new(
                    DriverRegistry::noop().expect("built-in storage connector registry"),
                ),
                runtime_config: runtime_config.clone(),
                config: config.clone(),
                audit_writer: self.audit_writer.clone(),
                audit_store: self.audit_store.clone(),
                account_store: self.account_store.clone(),
                task_queue: self.task_queue.clone(),
                audit_health_checkpoint: self.audit_health_checkpoint.clone(),
                clock: self.clock.clone(),
                system_config: self.system_config.clone(),
                policy_snapshot: Arc::new(PolicySnapshot::new()),
                cache: cache.clone(),
                config_sync,
                metrics: aster_drive_metrics::NoopMetrics::arc(),
                storage_change_bus: crate::services::events::storage_change::StorageChangeBus::new(
                    crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
                ),
            };
            let (kernel, worker) = crate::services::auth::kernel::AccountKernel::connect(
                crate::services::auth::kernel::AccountKernelInputs {
                    db,
                    runtime_config,
                    config: config.as_ref(),
                    cache,
                    audit_store: &self.audit_store,
                    mail_wakeup: mail_outbox.wakeup().clone(),
                    tasks: self.task_queue.clone(),
                    runtime_id,
                    clock: self.clock.clone(),
                    time_source: self.clock.time_source(),
                    rate_limiter: None,
                    hooks_runtime,
                },
            )
            .await
            .expect("the test account kernel should connect");
            tokio::spawn(worker.run(std::future::pending::<()>()));
            kernel
        }

        /// Connects every Forge store over `db`'s verified schema.
        pub async fn connect(db: &DatabaseConnection) -> Self {
            let clock = runtime_test_clock();
            let ready = SchemaPreflight::new(db, clock.clone())
                .require::<aster_forge_audit::AuditLogStore>()
                .require::<AccountStore>()
                .require::<aster_forge_config::system::SystemConfigStore>()
                .require::<aster_forge_runtime::RuntimeLeaseDbStore>()
                .require::<aster_forge_tasks::ScheduledTaskDbStore>()
                .require::<aster_forge_tasks::TaskStore>()
                .require::<MailOutboxStore>()
                .run()
                .await
                .expect("test Forge schema should verify");
            let handles = DbHandles::single(db.clone());
            let audit_store = aster_forge_audit::AuditLogStore::connect(&ready, handles)
                .expect("test audit store should connect");
            let account_store =
                AccountStore::connect(&ready, ()).expect("test account store should connect");
            let audit_writer = Arc::new(aster_forge_audit::AuditWriter::new(audit_store.clone()));
            audit_writer
                .start()
                .await
                .expect("test audit writer should start");
            let audit_health_checkpoint = Arc::new(Mutex::new(audit_writer.checkpoint()));
            let system_config = aster_forge_config::system::SystemConfigStore::connect(
                &ready,
                aster_forge_config::system::SystemConfigStoreConfig::new(
                    &crate::config::definitions::CONFIG_REGISTRY,
                    crate::config::definitions::DEPRECATED_SYSTEM_CONFIG_KEYS,
                ),
            )
            .expect("test system config store should connect");
            let runtime_lease_store = aster_forge_runtime::RuntimeLeaseDbStore::connect(&ready, ())
                .expect("test runtime lease store should connect");
            let scheduled_task_store = aster_forge_tasks::ScheduledTaskDbStore::connect(&ready, ())
                .expect("test scheduled task store should connect");
            let mail_outbox_store = MailOutboxStore::connect(&ready, RuntimeId::generate())
                .expect("test mail outbox store should connect");
            let task_queue = aster_forge_tasks::TaskQueue::new(
                aster_forge_tasks::TaskStore::connect(&ready, RuntimeId::generate())
                    .expect("test task store should connect"),
                aster_drive_migration::PRODUCT_NAMESPACE,
            );
            Self {
                audit_store,
                account_store,
                audit_writer,
                audit_health_checkpoint,
                system_config,
                runtime_lease_store,
                scheduled_task_store,
                mail_outbox_store,
                task_queue,
                clock,
            }
        }
    }

    /// The test audit writer over `db`, started for the test.
    pub async fn audit_writer(db: &DatabaseConnection) -> Arc<aster_forge_audit::AuditWriter> {
        TestForgeStores::connect(db).await.audit_writer
    }

    impl TestForgeStores {
        /// The process mail dispatcher over this state's outbox store and audit writer, as
        /// startup builds it.
        pub fn mail_outbox(
            &self,
            runtime_config: Arc<RuntimeConfig>,
            mail_sender: Arc<dyn aster_forge_mail::MailSender>,
        ) -> crate::services::mail::outbox::MailOutbox {
            mail_outbox(
                self.mail_outbox_store.clone(),
                OutboxMailHandler::new(OutboxMailHandlerParts {
                    runtime_config,
                    mail_sender,
                    audit_writer: self.audit_writer.clone(),
                }),
            )
        }
    }

    /// Seeds one active product account with its profile through Forge's account flows.
    ///
    /// Unit fixtures that start from a migrated database use this instead of writing the
    /// retired `users` table; Forge owns the account row and `account_profiles` holds the
    /// product fields.
    pub async fn create_test_account<S: super::SharedRuntimeState>(
        state: &S,
        username: &str,
        email: &str,
    ) -> crate::errors::Result<aster_drive_model::entities::user::Model> {
        let info = crate::services::auth::local::create_user_by_admin(
            state,
            username,
            email,
            "Test-passw0rd!",
            false,
        )
        .await?;
        crate::db::repository::user_repo::find_by_id(
            state.writer_db(),
            state.account_store(),
            info.id,
        )
        .await
    }

    /// Applies `update` to one live account's product profile row for tests.
    pub async fn update_test_account_profile<S: super::SharedRuntimeState>(
        state: &S,
        account_id: i64,
        update: impl FnOnce(&mut aster_drive_model::entities::account_profile::ActiveModel),
    ) -> crate::errors::Result<aster_drive_model::entities::account_profile::Model> {
        let profile =
            crate::db::repository::account_profile_repo::find_by_id(state.writer_db(), account_id)
                .await?
                .ok_or_else(|| {
                    crate::errors::AsterError::record_not_found(format!("user #{account_id}"))
                })?;
        let mut active = profile.into_active_model();
        update(&mut active);
        crate::db::repository::account_profile_repo::update(state.writer_db(), active).await
    }

    /// The minimal runtime state for tests that only need the cache and config paths.
    pub struct CacheOnlyState {
        cache: Arc<dyn aster_forge_cache::CacheBackend>,
        config: Arc<Config>,
        config_sync: aster_forge_config::system::ConfigSyncRuntime,
        audit_store: aster_forge_audit::AuditLogStore,
        account_store: AccountStore,
        audit_health_checkpoint: AuditHealthCheckpoint,
        system_config: aster_forge_config::system::SystemConfigStore,
        clock: Clock,
    }

    impl CacheOnlyState {
        /// Builds the state over a migrated in-memory SQLite database.
        pub async fn new() -> Self {
            let db = open_migrated_database().await;
            let forge = TestForgeStores::connect(&db).await;
            Self {
                cache: aster_forge_cache::create_cache(
                    &CacheConfig {
                        backend: "memory".to_string(),
                        ..Default::default()
                    },
                    aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
                    aster_forge_cache::CacheMetrics::disabled(),
                )
                .await
                .expect("the test memory cache should build"),
                config: Arc::new(Config::default()),
                config_sync: aster_forge_config::system::ConfigSyncRuntime::disabled(
                    aster_drive_migration::PRODUCT_NAMESPACE,
                    RuntimeId::generate(),
                ),
                audit_store: forge.audit_store,
                account_store: forge.account_store,
                audit_health_checkpoint: forge.audit_health_checkpoint,
                system_config: forge.system_config,
                clock: forge.clock,
            }
        }
    }

    impl StorageConnectorRuntimeState for CacheOnlyState {
        fn writer_db(&self) -> &DatabaseConnection {
            panic!("cache-only test state must not access writer_db")
        }

        fn driver_registry(&self) -> &Arc<DriverRegistry> {
            panic!("cache-only test state must not access driver_registry")
        }

        fn runtime_config(&self) -> &Arc<RuntimeConfig> {
            panic!("cache-only test state must not access runtime_config")
        }

        fn config(&self) -> &Arc<Config> {
            &self.config
        }
    }

    impl SharedRuntimeState for CacheOnlyState {
        fn audit_writer(&self) -> &Arc<aster_forge_audit::AuditWriter> {
            panic!("cache-only test state must not access audit_writer")
        }

        fn audit_store(&self) -> &aster_forge_audit::AuditLogStore {
            &self.audit_store
        }

        fn account_store(&self) -> &AccountStore {
            &self.account_store
        }

        fn account_kernel(&self) -> &AccountKernel {
            panic!("cache-only test state must not access account_kernel")
        }

        fn audit_health_checkpoint(&self) -> &AuditHealthCheckpoint {
            &self.audit_health_checkpoint
        }

        fn clock(&self) -> &Clock {
            &self.clock
        }

        fn system_config(&self) -> &aster_forge_config::system::SystemConfigStore {
            &self.system_config
        }

        fn reader_db(&self) -> &DatabaseConnection {
            panic!("cache-only test state must not access reader_db")
        }

        fn policy_snapshot(&self) -> &Arc<PolicySnapshot> {
            panic!("cache-only test state must not access policy_snapshot")
        }

        fn cache(&self) -> &Arc<dyn aster_forge_cache::CacheBackend> {
            &self.cache
        }

        fn config_sync(&self) -> &aster_forge_config::system::ConfigSyncRuntime {
            &self.config_sync
        }

        fn metrics(&self) -> &SharedMetricsRecorder {
            panic!("cache-only test state must not access metrics")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PrimaryAppState, SharedRuntimeState, StorageConnectorRuntimeState};
    use std::sync::Arc;

    async fn setup_state() -> PrimaryAppState {
        crate::runtime::test_support::primary_state().await
    }

    #[tokio::test]
    async fn primary_state_follower_view_shares_runtime_dependencies() {
        let state = setup_state().await;
        let follower = state.follower_view();

        assert!(Arc::ptr_eq(
            &state.driver_registry,
            follower.driver_registry()
        ));
        assert!(Arc::ptr_eq(
            &state.runtime_config,
            follower.runtime_config()
        ));
        assert!(Arc::ptr_eq(
            &state.policy_snapshot,
            follower.policy_snapshot()
        ));
        assert!(Arc::ptr_eq(&state.config, follower.config()));
        assert!(Arc::ptr_eq(&state.cache, follower.cache()));
        assert!(Arc::ptr_eq(
            &state.audit_health_checkpoint,
            SharedRuntimeState::audit_health_checkpoint(&follower)
        ));
        assert_eq!(
            state.writer_db().get_database_backend(),
            follower.writer_db().get_database_backend()
        );
        assert_eq!(
            state.reader_db().get_database_backend(),
            follower.reader_db().get_database_backend()
        );
        assert_eq!(
            StorageConnectorRuntimeState::writer_db(&state).get_database_backend(),
            StorageConnectorRuntimeState::writer_db(&follower).get_database_backend()
        );
        assert_eq!(
            SharedRuntimeState::reader_db(&state).get_database_backend(),
            SharedRuntimeState::reader_db(&follower).get_database_backend()
        );
    }
}
