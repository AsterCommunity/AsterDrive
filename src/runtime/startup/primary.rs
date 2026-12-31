use super::common::prepare_common;
use crate::config::node_mode::NodeRuntimeMode;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use crate::services::auth::account_runtime::AccountRuntimeHooks;
use crate::services::auth::kernel::{AccountKernel, AccountKernelInputs, FlowWorker};
use crate::services::mail::outbox::{OutboxMailHandler, OutboxMailHandlerParts, mail_outbox};
use std::sync::{Arc, Mutex};

/// 准备主节点运行时（配置和日志应在此之前初始化）
pub async fn prepare_primary(
    role: crate::runtime::role::ServeRole,
    logging_health: crate::runtime::LoggingHealth,
) -> Result<(PrimaryAppState, FlowWorker)> {
    let common = prepare_common(NodeRuntimeMode::Primary, role, logging_health).await?;

    let runtime_config = Arc::new(
        crate::config::RuntimeConfig::with_password_hash_max_concurrency(
            common.cfg.auth.password_hash_max_concurrency,
        )?,
    );
    runtime_config.reload(&common.stores.system_config).await?;
    let mail_sender = crate::services::mail::sender::runtime_sender(runtime_config.clone());
    let mail_outbox = mail_outbox(
        common.stores.mail_outbox_store.clone(),
        OutboxMailHandler::new(OutboxMailHandlerParts {
            runtime_config: runtime_config.clone(),
            mail_sender: mail_sender.clone(),
            audit_writer: common.stores.audit_writer.clone(),
        }),
    );
    let storage_change_bus =
        crate::services::events::storage_change::build_storage_change_bus(&common.cfg.config_sync)?;

    let remote_protocol = crate::runtime::PrimaryAppState::new_remote_protocol();
    remote_protocol.set_metrics(common.metrics.clone());
    remote_protocol.set_persistence_db(common.database.clone());
    remote_protocol.set_audit_runtime(runtime_config.clone(), common.stores.audit_writer.clone());
    remote_protocol.configure_tunnel_owner_directory(
        common.database.clone(),
        &common.cfg.deployment,
        common.config_sync.runtime_id().clone(),
        common.stores.runtime_lease_store.clone(),
        common.stores.clock.clone(),
    )?;
    common
        .driver_registry
        .set_remote_protocol(remote_protocol.clone());

    let mail_wakeup = mail_outbox.wakeup().clone();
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
        storage_change_bus: storage_change_bus.clone(),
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
        mode = NodeRuntimeMode::Primary.as_str(),
        "primary runtime state prepared"
    );

    let state = PrimaryAppState {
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
        mail_outbox_store: common.stores.mail_outbox_store,
        mail_outbox,
        task_queue: common.stores.task_queue,
        driver_registry: common.driver_registry,
        runtime_config,
        policy_snapshot: common.policy_snapshot,
        config: common.cfg,
        cache: common.cache,
        config_sync: common.config_sync,
        metrics: common.metrics,
        mail_sender,
        storage_change_bus,
        storage_event_streams: Default::default(),
        remote_protocol,
    };
    state.bind_account_runtime();
    Ok((state, flow_worker))
}
