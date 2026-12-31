use super::common::prepare_common;
use crate::config::node_mode::NodeRuntimeMode;
use crate::errors::Result;
use crate::runtime::FollowerAppState;
use crate::services::auth::account_runtime::AccountRuntimeHooks;
use crate::services::auth::kernel::{AccountKernel, AccountKernelInputs, FlowWorker};
use std::sync::{Arc, Mutex};

/// Follower runtime assembled by [`prepare_follower`], ready to be handed to
/// the assembly entry point.
pub struct PreparedFollowerRuntime {
    /// Shared follower application state consumed by all follower services.
    pub state: FollowerAppState,
    /// The account flows' deferred mail worker, run by the runtime assembly.
    pub flow_worker: FlowWorker,
}

/// 准备从节点运行时（配置和日志应在此之前初始化）
pub async fn prepare_follower(
    logging_health: crate::runtime::LoggingHealth,
) -> Result<PreparedFollowerRuntime> {
    let common = prepare_common(
        NodeRuntimeMode::Follower,
        crate::runtime::role::ServeRole::All,
        logging_health,
    )
    .await?;
    let runtime_config = Arc::new(
        crate::config::RuntimeConfig::with_password_hash_max_concurrency(
            common.cfg.auth.password_hash_max_concurrency,
        )?,
    );
    runtime_config.reload(&common.stores.system_config).await?;
    let mail_wakeup = aster_forge_tasks::TaskWakeup::default();
    let audit_health_checkpoint = Arc::new(Mutex::new(common.stores.audit_writer.checkpoint()));
    let hooks_runtime = AccountRuntimeHooks {
        writer: common.database.clone(),
        driver_registry: Arc::clone(&common.driver_registry),
        runtime_config: runtime_config.clone(),
        config: Arc::clone(&common.cfg),
        audit_writer: common.stores.audit_writer.clone(),
        audit_store: common.stores.audit_store.clone(),
        account_store: common.stores.account_store.clone(),
        task_queue: common.stores.task_queue.clone(),
        audit_health_checkpoint: Arc::clone(&audit_health_checkpoint),
        clock: common.stores.clock.clone(),
        system_config: common.stores.system_config.clone(),
        policy_snapshot: Arc::clone(&common.policy_snapshot),
        cache: Arc::clone(&common.cache),
        config_sync: common.config_sync.clone(),
        metrics: common.metrics.clone(),
        storage_change_bus: crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        ),
    };
    let (account_kernel, flow_worker) = AccountKernel::connect(AccountKernelInputs {
        db: &common.database,
        runtime_config: runtime_config.clone(),
        config: common.cfg.as_ref(),
        cache: common.cache.clone(),
        audit_store: &common.stores.audit_store,
        mail_wakeup,
        tasks: common.stores.task_queue.clone(),
        runtime_id: common.config_sync.runtime_id().clone(),
        clock: common.stores.clock.clone(),
        time_source: common.stores.clock.time_source(),
        rate_limiter: None,
        hooks_runtime,
    })
    .await?;

    tracing::debug!(
        mode = NodeRuntimeMode::Follower.as_str(),
        "follower runtime state prepared"
    );

    Ok(PreparedFollowerRuntime {
        state: FollowerAppState {
            binding_health: Default::default(),
            db_handles: common.db_handles,
            clock: common.stores.clock,
            audit_writer: common.stores.audit_writer,
            audit_store: common.stores.audit_store,
            account_store: common.stores.account_store,
            account_kernel,
            audit_health_checkpoint,
            logging_health: common.logging_health,
            logging_sink_baseline: Default::default(),
            system_config: common.stores.system_config,
            runtime_lease_store: common.stores.runtime_lease_store,
            scheduled_task_store: common.stores.scheduled_task_store,
            driver_registry: common.driver_registry,
            runtime_config,
            policy_snapshot: common.policy_snapshot,
            config: common.cfg,
            cache: common.cache,
            config_sync: common.config_sync,
            metrics: common.metrics,
        },
        flow_worker,
    })
}
