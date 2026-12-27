//! The runtime handles Drive's account hooks need outside the auth stores:
//! the administrator guard row and the transaction state the account purge
//! records effects into.

use std::sync::Arc;

use aster_drive_metrics::SharedMetricsRecorder;
use aster_forge_audit::{AuditLogStore, AuditWriter};
use aster_forge_auth::accounts::AccountStore;
use aster_forge_cache::CacheBackend;
use aster_forge_config::system::{ConfigSyncRuntime, SystemConfigStore};
use aster_forge_db::clock::Clock;
use sea_orm::DatabaseConnection;

use crate::config::{Config, RuntimeConfig};
use crate::runtime::{
    AuditHealthCheckpoint, SharedRuntimeState, StorageChangeRuntimeState,
    StorageConnectorRuntimeState,
};
use crate::services::auth::kernel::AccountKernel;
use crate::services::events::storage_change::StorageChangeBus;
use crate::storage::{DriverRegistry, PolicySnapshot};

/// Drive's handles for `DriveAccountHooks`: assembled once when the account
/// kernel connects, so the hooks can run the administrator guard and build the
/// commit effects of each purge batch without holding the account kernel
/// (which contains the hooks).
#[derive(Clone)]
pub struct AccountRuntimeHooks {
    /// Writer database.
    pub writer: DatabaseConnection,
    /// Storage driver registry.
    pub driver_registry: Arc<DriverRegistry>,
    /// Live runtime configuration.
    pub runtime_config: Arc<RuntimeConfig>,
    /// Static startup configuration.
    pub config: Arc<Config>,
    /// Buffered audit writer.
    pub audit_writer: Arc<AuditWriter>,
    /// Forge audit log store.
    pub audit_store: AuditLogStore,
    /// Forge account store.
    pub account_store: AccountStore,
    /// Forge task queue, for workspace admission checks.
    pub task_queue: aster_forge_tasks::TaskQueue,
    /// Audit writer health checkpoint.
    pub audit_health_checkpoint: AuditHealthCheckpoint,
    /// Process clock.
    pub clock: Clock,
    /// Forge system configuration store.
    pub system_config: SystemConfigStore,
    /// Storage policy snapshot.
    pub policy_snapshot: Arc<PolicySnapshot>,
    /// Process cache.
    pub cache: Arc<dyn CacheBackend>,
    /// Cross-instance configuration synchronization.
    pub config_sync: ConfigSyncRuntime,
    /// Metrics recorder.
    pub metrics: SharedMetricsRecorder,
    /// Local and cross-instance storage change bus.
    pub storage_change_bus: StorageChangeBus,
}

impl AccountRuntimeHooks {
    /// Captures the primary state's current handles for the account hooks.
    #[must_use]
    pub(crate) fn from_primary_state(state: &crate::runtime::PrimaryAppState) -> Self {
        Self {
            writer: state.writer_db().clone(),
            driver_registry: Arc::clone(&state.driver_registry),
            runtime_config: Arc::clone(&state.runtime_config),
            config: Arc::clone(&state.config),
            audit_writer: Arc::clone(&state.audit_writer),
            audit_store: state.audit_store.clone(),
            account_store: state.account_store.clone(),
            task_queue: state.task_queue.clone(),
            audit_health_checkpoint: Arc::clone(&state.audit_health_checkpoint),
            clock: state.clock.clone(),
            system_config: state.system_config.clone(),
            policy_snapshot: Arc::clone(&state.policy_snapshot),
            cache: Arc::clone(&state.cache),
            config_sync: state.config_sync.clone(),
            metrics: state.metrics.clone(),
            storage_change_bus: state.storage_change_bus.clone(),
        }
    }
}

/// A temporary `SharedRuntimeState` view over [`AccountRuntimeHooks`] and a
/// strong handle to the account kernel, for `StorageCommitEffects::new`.
///
/// The account kernel owns the hooks, so the hooks cannot hold a strong kernel
/// reference themselves; the weak handle is upgraded for each purge batch and
/// dropped with the batch's effects, which keeps the kernel alive only while
/// the transaction and its effects run.
pub(crate) struct AccountRuntimeEffectState<'a> {
    hooks: &'a AccountRuntimeHooks,
    kernel: Arc<AccountKernel>,
}

impl<'a> AccountRuntimeEffectState<'a> {
    /// Builds the view for one purge batch.
    #[must_use]
    pub(crate) fn new(hooks: &'a AccountRuntimeHooks, kernel: Arc<AccountKernel>) -> Self {
        Self { hooks, kernel }
    }
}

impl StorageConnectorRuntimeState for AccountRuntimeEffectState<'_> {
    fn writer_db(&self) -> &DatabaseConnection {
        &self.hooks.writer
    }

    fn driver_registry(&self) -> &Arc<DriverRegistry> {
        &self.hooks.driver_registry
    }

    fn runtime_config(&self) -> &Arc<RuntimeConfig> {
        &self.hooks.runtime_config
    }

    fn config(&self) -> &Arc<Config> {
        &self.hooks.config
    }
}

impl SharedRuntimeState for AccountRuntimeEffectState<'_> {
    fn audit_writer(&self) -> &Arc<AuditWriter> {
        &self.hooks.audit_writer
    }

    fn audit_store(&self) -> &AuditLogStore {
        &self.hooks.audit_store
    }

    fn account_store(&self) -> &AccountStore {
        &self.hooks.account_store
    }

    fn account_kernel(&self) -> &AccountKernel {
        &self.kernel
    }

    fn audit_health_checkpoint(&self) -> &AuditHealthCheckpoint {
        &self.hooks.audit_health_checkpoint
    }

    fn clock(&self) -> &Clock {
        &self.hooks.clock
    }

    fn system_config(&self) -> &SystemConfigStore {
        &self.hooks.system_config
    }

    fn reader_db(&self) -> &DatabaseConnection {
        &self.hooks.writer
    }

    fn policy_snapshot(&self) -> &Arc<PolicySnapshot> {
        &self.hooks.policy_snapshot
    }

    fn cache(&self) -> &Arc<dyn CacheBackend> {
        &self.hooks.cache
    }

    fn config_sync(&self) -> &ConfigSyncRuntime {
        &self.hooks.config_sync
    }

    fn metrics(&self) -> &SharedMetricsRecorder {
        &self.hooks.metrics
    }
}

impl StorageChangeRuntimeState for AccountRuntimeEffectState<'_> {
    fn storage_change_bus(&self) -> &StorageChangeBus {
        &self.hooks.storage_change_bus
    }
}
