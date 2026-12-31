//! Test support for reconnecting the account kernel.

use aster_drive::runtime::PrimaryAppState;

/// Replaces the account kernel with a fresh one whose deferred mail worker never starts, so
/// registration mail queueing is refused with `RequestRefused::WorkerStopped`.
pub async fn reconnect_without_mail_worker(state: &mut PrimaryAppState) {
    reconnect(state, false).await;
}

pub(super) async fn reconnect(state: &mut PrimaryAppState, start_mail_worker: bool) {
    let hooks_runtime = aster_drive::services::auth::account_runtime::AccountRuntimeHooks {
        writer: state.writer_db().clone(),
        driver_registry: std::sync::Arc::clone(&state.driver_registry),
        runtime_config: state.runtime_config.clone(),
        config: state.config.clone(),
        audit_writer: state.audit_writer.clone(),
        audit_store: state.audit_store.clone(),
        account_store: state.account_store.clone(),
        task_queue: state.task_queue.clone(),
        audit_health_checkpoint: state.audit_health_checkpoint.clone(),
        clock: state.clock.clone(),
        system_config: state.system_config.clone(),
        policy_snapshot: std::sync::Arc::clone(&state.policy_snapshot),
        cache: state.cache.clone(),
        config_sync: state.config_sync.clone(),
        metrics: state.metrics.clone(),
        storage_change_bus: state.storage_change_bus.clone(),
    };
    let (account_kernel, flow_worker) =
        aster_drive::services::auth::kernel::AccountKernel::connect(
            aster_drive::services::auth::kernel::AccountKernelInputs {
                db: state.writer_db(),
                runtime_config: state.runtime_config.clone(),
                config: state.config.as_ref(),
                cache: state.cache.clone(),
                audit_store: &state.audit_store,
                mail_wakeup: state.mail_outbox.wakeup().clone(),
                tasks: state.task_queue.clone(),
                runtime_id: state.config_sync.runtime_id().clone(),
                clock: state.clock.clone(),
                time_source: std::sync::Arc::new(aster_forge_utils::time::SystemClock),
                rate_limiter: None,
                hooks_runtime,
            },
        )
        .await
        .expect("the test account kernel should reconnect");
    if start_mail_worker {
        tokio::spawn(flow_worker.run(std::future::pending::<()>()));
    } else {
        drop(flow_worker);
    }
    state.account_kernel = account_kernel;
}
