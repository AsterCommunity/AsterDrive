use super::common::prepare_common;
use crate::config::node_mode::NodeRuntimeMode;
use crate::errors::Result;
use crate::runtime::FollowerAppState;
use std::sync::{Arc, Mutex};

/// Follower runtime assembled by [`prepare_follower`], ready to be handed to
/// the assembly entry point.
pub struct PreparedFollowerRuntime {
    /// Shared follower application state consumed by all follower services.
    pub state: FollowerAppState,
}

/// 准备从节点运行时（配置和日志应在此之前初始化）
pub async fn prepare_follower() -> Result<PreparedFollowerRuntime> {
    let common = prepare_common(
        NodeRuntimeMode::Follower,
        crate::runtime::role::ServeRole::All,
    )
    .await?;
    let runtime_config = Arc::new(
        crate::config::RuntimeConfig::with_password_hash_max_concurrency(
            common.cfg.auth.password_hash_max_concurrency,
        )?,
    );
    runtime_config.reload(&common.stores.system_config).await?;
    let audit_health_checkpoint = Arc::new(Mutex::new(common.stores.audit_writer.checkpoint()));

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
            audit_health_checkpoint,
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
    })
}
