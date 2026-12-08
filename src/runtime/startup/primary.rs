use super::common::prepare_common;
use crate::config::node_mode::NodeRuntimeMode;
use crate::errors::Result;
use crate::runtime::PrimaryAppState;
use std::sync::Arc;

/// 准备主节点运行时（配置和日志应在此之前初始化）
pub async fn prepare_primary(role: crate::runtime::role::ServeRole) -> Result<PrimaryAppState> {
    let common = prepare_common(NodeRuntimeMode::Primary, role).await?;

    let runtime_config = Arc::new(
        crate::config::RuntimeConfig::with_password_hash_max_concurrency(
            common.cfg.auth.password_hash_max_concurrency,
            crate::services::auth::credentials::login_backoff(
                &common.cfg.rate_limit,
                common.cache.clone(),
                common.forge_stores.time_source.clone(),
            ),
        )?,
    );
    runtime_config
        .reload(&common.forge_stores.system_config)
        .await?;
    // Built now so a failure refuses startup instead of the first login.
    runtime_config.credential_verifiers().await?;
    let mail_sender = crate::services::mail::sender::runtime_sender(runtime_config.clone());
    let rate_limiter = crate::api::middleware::rate_limit::start_rate_limiter(
        common.cache.clone(),
        &common.cfg.rate_limit,
        common.forge_stores.time_source.clone(),
    )
    .await?;
    let storage_change_bus =
        crate::services::events::storage_change::build_storage_change_bus(&common.cfg.config_sync)?;

    let remote_protocol = crate::runtime::PrimaryAppState::new_remote_protocol();
    remote_protocol.set_metrics(common.metrics.clone());
    remote_protocol.set_persistence_db(common.db_handles.writer().clone());
    remote_protocol.set_audit_runtime(runtime_config.clone(), common.audit_writer.clone());
    remote_protocol.configure_tunnel_owner_directory(
        common.db_handles.writer().clone(),
        common.forge_stores.runtime_leases.clone(),
        &common.cfg.deployment,
        common.forge_stores.instance.clone(),
    )?;
    common
        .driver_registry
        .set_remote_protocol(remote_protocol.clone());

    tracing::debug!(
        mode = NodeRuntimeMode::Primary.as_str(),
        "primary runtime state prepared"
    );

    Ok(PrimaryAppState {
        db_handles: common.db_handles,
        forge_stores: common.forge_stores,
        audit_writer: common.audit_writer,
        driver_registry: common.driver_registry,
        runtime_config,
        policy_snapshot: common.policy_snapshot,
        config: common.cfg,
        cache: common.cache,
        rate_limiter,
        config_sync: common.config_sync,
        metrics: common.metrics,
        mail_sender,
        storage_change_bus,
        storage_event_streams: Default::default(),
        background_task_dispatch_wakeup: aster_forge_tasks::TaskWakeup::default(),
        remote_protocol,
    })
}
