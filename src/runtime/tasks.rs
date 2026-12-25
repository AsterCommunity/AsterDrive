//! 运行时子模块：`tasks`。
//!
//! Forge 的租约调度组运行 Drive 自己的维护任务与各 Forge 领域的 upkeep；产品只注册任务。

use std::future::Future;
use std::time::Duration;

use actix_web::web;
use aster_forge_tasks::{
    BackgroundTaskComponent, BackgroundTasks, LeasedScheduledRuntimeConfig, PeriodicTask,
    RecordedTaskHooks, ScheduledRunOutcome, ScheduledRuntimeTaskGroup, ScheduledTask,
    ScheduledTaskName, TaskRuntimeStatus, UpkeepSettings, run_periodic_task,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use tokio_util::sync::CancellationToken;

use super::{PrimaryAppState, SharedRuntimeState as _};
use crate::config::definitions::Product;
use crate::services::task::SystemRuntimeTaskKind;

const MAINTENANCE_CLEANUP_JITTER_CAP: Duration = Duration::from_secs(30);
/// 单实例调度组的运行时租约键（反向域名）。
const BACKGROUND_TASK_RUNTIME_LEASE_ID: ReverseDns =
    ReverseDns::new("com.astercosm.drive.background-tasks");
const BACKGROUND_TASK_RUNTIME_LEASE_TTL: Duration = Duration::from_secs(30);
const BACKGROUND_TASK_RUNTIME_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const BACKGROUND_TASK_RUNTIME_LEASE_STANDBY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const SCHEDULED_TASK_CLAIM_TTL: Duration = Duration::from_secs(120);

const UPLOAD_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("upload-cleanup");
const COMPLETED_UPLOAD_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("completed-upload-cleanup");
const BLOB_RECONCILE: ScheduledTaskName = ScheduledTaskName::new("blob-reconcile");
const SYSTEM_HEALTH_CHECK: ScheduledTaskName = ScheduledTaskName::new("system-health-check");
const TRASH_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("trash-cleanup");
const TEAM_ARCHIVE_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("team-archive-cleanup");
const LOCK_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("lock-cleanup");
const AUTH_SESSION_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("auth-session-cleanup");
const EXTERNAL_AUTH_FLOW_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("external-auth-flow-cleanup");
const MFA_FLOW_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("mfa-flow-cleanup");
const WORKSPACE_ACTIVITY_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("workspace-activity-cleanup");
const WOPI_SESSION_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("wopi-session-cleanup");

async fn cleanup_local_task_artifacts(
    s: web::Data<PrimaryAppState>,
) -> crate::services::task::RuntimeTaskRunOutcome {
    // task-cleanup 只清理过期任务产物，不删任务记录。
    // 也就是说 admin/tasks 里的历史事件仍然保留，只是 temp 目录会被回收。
    match crate::services::task::cleanup_expired(s.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired task artifacts");
            crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                "cleaned up {count} expired task artifacts"
            )))
        }
        Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
        Err(error) => {
            tracing::warn!("background task cleanup failed: {error}");
            crate::services::task::RuntimeTaskRunOutcome::failed(
                Some("Task artifact cleanup failed".to_string()),
                error.to_string(),
            )
        }
    }
}

async fn record_runtime_task_outcome(
    state: web::Data<PrimaryAppState>,
    name: SystemRuntimeTaskKind,
    started_at: chrono::DateTime<chrono::Utc>,
    finished_at: chrono::DateTime<chrono::Utc>,
    outcome: crate::services::task::RuntimeTaskRunOutcome,
) {
    if let Err(error) = crate::services::task::record_runtime_task_run(
        state.get_ref(),
        name,
        started_at,
        finished_at,
        &outcome,
    )
    .await
    {
        tracing::warn!(%error, task = %name, "failed to record runtime task outcome");
    }
}

fn build_background_tasks_base(
    metrics: &aster_drive_metrics::SharedMetricsRecorder,
    shutdown_token: CancellationToken,
) -> BackgroundTasks {
    let mut tasks = BackgroundTasks::with_shutdown_token(shutdown_token);
    if let Some(task) = metrics.system_metrics_updater_task(tasks.shutdown_token()) {
        tasks.push(task);
    }
    tasks
}

/// Spawn maintenance for resources owned by this Primary process, independently of its role.
pub fn spawn_primary_background_tasks(
    state: web::Data<PrimaryAppState>,
    shutdown_token: CancellationToken,
) -> BackgroundTasks {
    let grace = state.config.worker.consumer_config();
    let mut tasks = build_background_tasks_base(&state.metrics, shutdown_token)
        .with_shutdown_grace(
            grace.drain_timeout + grace.cancellation_timeout + Duration::from_secs(5),
        );
    let shutdown_token = tasks.shutdown_token();
    let clock = state.clock.clone();
    tasks.push(run_periodic_task(PeriodicTask {
        name: SystemRuntimeTaskKind::TaskCleanup,
        task_name: SystemRuntimeTaskKind::TaskCleanup.as_str(),
        interval_fn: maintenance_cleanup_interval_for_web_state,
        jitter_cap: Some(MAINTENANCE_CLEANUP_JITTER_CAP),
        shutdown_token: shutdown_token.clone(),
        state: state.clone(),
        clock,
        hooks: RecordedTaskHooks::new(
            cleanup_local_task_artifacts,
            |panic| {
                crate::services::task::RuntimeTaskRunOutcome::failed(
                    Some("Task cleanup panicked".to_string()),
                    panic,
                )
            },
            record_runtime_task_outcome,
        ),
    }));
    if state.metrics.enabled() {
        tasks.push(metrics_sampling_loop(
            state.clone(),
            shutdown_token.clone(),
            |state| async move {
                crate::services::ops::metrics::sample_primary(state.get_ref()).await;
            },
        ));
    }

    if state.config_sync().enabled() {
        tasks.push(spawn_config_reload_subscription(
            shutdown_token.clone(),
            state.clone(),
        ));
    }
    if state.storage_change_bus.has_transport() {
        tasks.push(spawn_storage_change_subscription(
            shutdown_token.clone(),
            state.clone(),
        ));
    }

    tasks
}

/// 构建租约调度组组件及其状态，供角色的就绪探针读取。
pub(crate) fn scheduled_tasks_component(
    state: web::Data<PrimaryAppState>,
) -> crate::errors::Result<(BackgroundTaskComponent, TaskRuntimeStatus)> {
    let lease = aster_forge_runtime::RuntimeLeaseConfig::new(
        BACKGROUND_TASK_RUNTIME_LEASE_ID,
        state.config_sync.runtime_id().clone(),
    )
    .ttl(BACKGROUND_TASK_RUNTIME_LEASE_TTL)
    .renew_interval(BACKGROUND_TASK_RUNTIME_LEASE_RENEW_INTERVAL)
    .standby_retry_interval(BACKGROUND_TASK_RUNTIME_LEASE_STANDBY_RETRY_INTERVAL);
    let scheduler = LeasedScheduledRuntimeConfig::new(
        aster_drive_migration::PRODUCT_NAMESPACE,
        lease,
        state.runtime_lease_store().clone(),
        state.scheduled_task_store().clone(),
    )
    .claim_ttl(SCHEDULED_TASK_CLAIM_TTL)
    .map_err(crate::errors::AsterError::from)?;
    let status = scheduler.status();
    let shutdown_grace = shutdown_grace(state.get_ref());
    let component = BackgroundTaskComponent::new(super::components::TASK_SCHEDULER_COMPONENT)
        .spawn(move |stop| {
            let mut tasks =
                BackgroundTasks::with_shutdown_token_and_grace(stop.clone(), shutdown_grace);
            let shutdown_token = tasks.shutdown_token();
            let upkeep = UpkeepSettings::new(
                state.runtime_config().values().clone(),
                &crate::config::operations::MAINTENANCE_CLEANUP_INTERVAL_SECS,
            );
            tasks.push(async move {
                scheduler
                    .run(shutdown_token, move |group| {
                        register_scheduled_tasks(group, &state, &upkeep);
                    })
                    .await;
            });
            tasks
        });
    Ok((component, status))
}

fn register_scheduled_tasks(
    group: &mut ScheduledRuntimeTaskGroup<'_>,
    state: &web::Data<PrimaryAppState>,
    upkeep: &UpkeepSettings<Product>,
) {
    let jitter = Some(MAINTENANCE_CLEANUP_JITTER_CAP);
    register_task(
        group,
        state,
        UPLOAD_CLEANUP,
        "Upload cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::files::upload::cleanup_expired(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired upload sessions");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired upload sessions"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("upload cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Upload cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        COMPLETED_UPLOAD_CLEANUP,
        "Completed upload cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::ops::maintenance::cleanup_expired_completed_upload_sessions(
                s.get_ref(),
            )
            .await
            {
                Ok(stats)
                    if stats.completed_sessions_deleted > 0
                        || stats.file_create_idempotencies_deleted > 0 =>
                {
                    tracing::info!(
                        deleted = stats.completed_sessions_deleted,
                        broken = stats.broken_completed_sessions_deleted,
                        file_create_idempotencies_deleted = stats.file_create_idempotencies_deleted,
                        "cleaned up expired completed uploads and file-create idempotencies"
                    );
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "deleted {} completed sessions ({} broken) and {} file-create idempotencies",
                        stats.completed_sessions_deleted,
                        stats.broken_completed_sessions_deleted,
                        stats.file_create_idempotencies_deleted,
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("completed upload session cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Completed upload cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        BLOB_RECONCILE,
        "Blob reconcile",
        blob_reconcile_interval,
        None,
        |s| async move {
            match crate::services::ops::maintenance::reconcile_blob_state(s.get_ref()).await {
                Ok(stats) if stats.failed_blobs > 0 => {
                    tracing::warn!(
                        ref_count_fixed = stats.ref_count_fixed,
                        orphan_blobs_deleted = stats.orphan_blobs_deleted,
                        failed_blobs = stats.failed_blobs,
                        "blob reconcile finished with failed blobs"
                    );
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Blob reconcile finished with failed blobs".to_string()),
                        format!(
                            "fixed {} ref counts, deleted {} orphan blobs, {} blobs failed and are retried next run",
                            stats.ref_count_fixed, stats.orphan_blobs_deleted, stats.failed_blobs
                        ),
                    )
                }
                Ok(stats) if stats.ref_count_fixed > 0 || stats.orphan_blobs_deleted > 0 => {
                    tracing::info!(
                        ref_count_fixed = stats.ref_count_fixed,
                        orphan_blobs_deleted = stats.orphan_blobs_deleted,
                        "reconciled blob state"
                    );
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "fixed {} ref counts, deleted {} orphan blobs",
                        stats.ref_count_fixed, stats.orphan_blobs_deleted
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("blob reconcile failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Blob reconcile failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        SYSTEM_HEALTH_CHECK,
        "System health check",
        system_health_check_interval,
        None,
        |s| async move {
            let report =
                crate::services::ops::health::run_primary_system_health_checks(s.get_ref()).await;
            if report.has_issues() {
                tracing::warn!(
                    details = %report.details(),
                    "system health check found unhealthy components"
                );
            } else {
                tracing::info!(
                    summary = %report.summary(),
                    "system health check completed"
                );
            }
            report.into()
        },
    );
    register_task(
        group,
        state,
        TRASH_CLEANUP,
        "Trash cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::files::trash::cleanup_expired(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired trash entries");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired trash entries"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("trash cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Trash cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        TEAM_ARCHIVE_CLEANUP,
        "Team archive cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::workspace::team::cleanup_expired_archived_teams(s.get_ref())
                .await
            {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired archived teams");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired archived teams"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("team archive cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Team archive cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        LOCK_CLEANUP,
        "Lock cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::files::lock::cleanup_expired(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired locks");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired locks"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("lock cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Lock cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        AUTH_SESSION_CLEANUP,
        "Auth session cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::auth::local::cleanup_expired_auth_sessions(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired auth sessions");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired auth sessions"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("auth session cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Auth session cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        EXTERNAL_AUTH_FLOW_CLEANUP,
        "External auth flow cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::auth::external::cleanup_expired_flows(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired external auth flows");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired external auth flows"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("external auth flow cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("External auth flow cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        MFA_FLOW_CLEANUP,
        "MFA flow cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::auth::mfa::cleanup_expired_flows(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired MFA flows");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired MFA flows"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("MFA flow cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("MFA flow cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        WORKSPACE_ACTIVITY_CLEANUP,
        "Workspace activity cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::workspace::activity::cleanup_expired(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired workspace activities");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired workspace activities"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("workspace activity cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("Workspace activity cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    register_task(
        group,
        state,
        WOPI_SESSION_CLEANUP,
        "WOPI session cleanup",
        maintenance_cleanup_interval,
        jitter,
        |s| async move {
            match crate::services::preview::wopi::cleanup_expired(s.get_ref()).await {
                Ok(count) if count > 0 => {
                    tracing::info!("cleaned up {count} expired WOPI sessions");
                    crate::services::task::RuntimeTaskRunOutcome::succeeded(Some(format!(
                        "cleaned up {count} expired WOPI sessions"
                    )))
                }
                Ok(_) => crate::services::task::RuntimeTaskRunOutcome::quiet(),
                Err(error) => {
                    tracing::warn!("WOPI session cleanup failed: {error}");
                    crate::services::task::RuntimeTaskRunOutcome::failed(
                        Some("WOPI session cleanup failed".to_string()),
                        error.to_string(),
                    )
                }
            }
        },
    );
    group.register(
        state
            .audit_store()
            .upkeep(upkeep, &crate::config::audit::AUDIT_LOG_RETENTION_DAYS),
    );
    group.register(state.mail_outbox_store().upkeep(
        upkeep,
        &crate::config::operations::MAIL_OUTBOX_RETENTION_DAYS,
    ));
}

fn register_task<F, Fut>(
    group: &mut ScheduledRuntimeTaskGroup<'_>,
    state: &web::Data<PrimaryAppState>,
    name: ScheduledTaskName,
    display_name: &'static str,
    interval: fn(&PrimaryAppState) -> Duration,
    jitter_cap: Option<Duration>,
    run: F,
) where
    F: Fn(web::Data<PrimaryAppState>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = crate::services::task::RuntimeTaskRunOutcome> + Send + 'static,
{
    let interval_state = state.clone();
    let run_state = state.clone();
    group.register(ScheduledTask {
        name,
        display_name,
        interval: move || interval(&interval_state),
        jitter_cap,
        run: move || {
            let state = run_state.clone();
            async move { outcome_to_scheduled(run(state).await) }
        },
    });
}

fn outcome_to_scheduled(
    outcome: crate::services::task::RuntimeTaskRunOutcome,
) -> ScheduledRunOutcome {
    use crate::services::task::RuntimeTaskRunOutcome;
    match outcome {
        RuntimeTaskRunOutcome::Quiet => ScheduledRunOutcome::Idle,
        RuntimeTaskRunOutcome::Succeeded {
            summary: Some(summary),
            ..
        } => ScheduledRunOutcome::Worked { summary },
        RuntimeTaskRunOutcome::Succeeded { summary: None, .. } => ScheduledRunOutcome::Idle,
        RuntimeTaskRunOutcome::Failed {
            summary, error, ..
        } => ScheduledRunOutcome::Failed {
            code: "runtime_task_failed",
            text: summary.unwrap_or(error),
        },
    }
}

pub(crate) fn spawn_task_consumers(
    state: web::Data<PrimaryAppState>,
    statuses: Vec<aster_forge_tasks::TaskRuntimeStatus>,
    stop: CancellationToken,
) -> BackgroundTasks {
    let budget = state.config.worker.consumer_config();
    let mut tasks = BackgroundTasks::with_shutdown_token(stop.clone()).with_shutdown_grace(
        budget.drain_timeout + budget.cancellation_timeout + Duration::from_secs(5),
    );
    crate::services::task::dispatch::spawn_consumers(state, statuses, stop, &mut tasks);
    tasks
}

fn shutdown_grace(state: &PrimaryAppState) -> Duration {
    let budget = state.config.worker.consumer_config();
    budget
        .drain_timeout
        .saturating_add(budget.cancellation_timeout)
        .saturating_add(Duration::from_secs(5))
}

async fn spawn_storage_change_subscription(
    shutdown_token: CancellationToken,
    state: web::Data<PrimaryAppState>,
) {
    crate::services::events::storage_change::run_cross_instance_subscription(
        state.into_inner(),
        shutdown_token,
    )
    .await;
}

/// Spawn only follower-safe background tasks.
pub fn spawn_follower_background_tasks(
    state: web::Data<super::FollowerAppState>,
    shutdown_token: CancellationToken,
) -> BackgroundTasks {
    tracing::info!("follower mode enabled; skipping primary-only background tasks");
    let mut tasks = build_background_tasks_base(&state.metrics, shutdown_token);
    let shutdown_token = tasks.shutdown_token();
    if state.metrics.enabled() {
        tasks.push(metrics_sampling_loop(
            state.clone(),
            shutdown_token.clone(),
            |state| async move {
                crate::services::ops::metrics::sample_capacity(state.get_ref()).await;
                state.db_handles.record_pool_metrics("main");
            },
        ));
    }

    if state.config_sync().enabled() {
        tasks.push(spawn_config_reload_subscription(
            shutdown_token.clone(),
            state.clone(),
        ));
    }
    tasks.push(
        crate::storage::remote_protocol::tunnel::client::run_follower_tunnel_worker(
            state,
            shutdown_token,
        ),
    );
    tasks
}

fn spawn_config_reload_subscription<S>(
    shutdown_token: CancellationToken,
    state: web::Data<S>,
) -> impl Future<Output = ()> + Send + 'static
where
    S: super::SharedRuntimeState + Send + Sync + 'static,
{
    let runtime = state.config_sync().clone();
    let state = state.into_inner();
    async move {
        if let Err(error) = crate::services::ops::config::runtime::run_config_reload_subscription(
            state,
            runtime,
            shutdown_token,
        )
        .await
        {
            tracing::warn!(
                error = %error,
                "runtime config reload subscription terminated unexpectedly"
            );
        }
    }
}

fn mail_outbox_dispatch_interval_for_web_state(state: &web::Data<PrimaryAppState>) -> Duration {
    Duration::from_secs(
        crate::config::operations::mail_outbox_dispatch_interval_secs(&state.runtime_config),
    )
}

fn maintenance_cleanup_interval(state: &PrimaryAppState) -> Duration {
    Duration::from_secs(
        crate::config::operations::maintenance_cleanup_interval_secs(&state.runtime_config),
    )
}

fn maintenance_cleanup_interval_for_web_state(state: &web::Data<PrimaryAppState>) -> Duration {
    maintenance_cleanup_interval(state.get_ref())
}

fn blob_reconcile_interval(state: &PrimaryAppState) -> Duration {
    Duration::from_secs(crate::config::operations::blob_reconcile_interval_secs(
        &state.runtime_config,
    ))
}

fn system_health_check_interval(state: &PrimaryAppState) -> Duration {
    Duration::from_secs(
        crate::config::operations::remote_node_health_test_interval_secs(&state.runtime_config),
    )
}

async fn metrics_sampling_loop<S, F, Fut>(
    state: web::Data<S>,
    shutdown: CancellationToken,
    sample: F,
) where
    S: Send + Sync + 'static,
    F: Fn(web::Data<S>) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! { biased; () = shutdown.cancelled() => break, _ = interval.tick() => {} }
        tokio::select! { biased; () = shutdown.cancelled() => break, () = sample(state.clone()) => {} }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::PrimaryAppState;
    use actix_web::web;

    pub async fn setup_primary_state() -> web::Data<PrimaryAppState> {
        web::Data::new(crate::runtime::test_support::primary_state().await)
    }
}

#[cfg(test)]
mod metrics_sampling_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn cancelled_sampler_never_starts_database_work() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let stop = CancellationToken::new();
        stop.cancel();
        metrics_sampling_loop(web::Data::new(()), stop, move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            async {}
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sampler_runs_immediately_and_cancels_an_inflight_sample() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let stop = CancellationToken::new();
        let worker_stop = stop.clone();
        let worker_entered = entered.clone();
        let worker = tokio::spawn(metrics_sampling_loop(
            web::Data::new(()),
            worker_stop,
            move |_| {
                let entered = worker_entered.clone();
                async move {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
            },
        ));
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn follower_background_tasks_stop_on_shutdown() {
        let state = web::Data::new(crate::runtime::test_support::primary_state().await.follower_view());
        let stop = CancellationToken::new();
        let tasks = spawn_follower_background_tasks(state, stop.clone());
        tokio::time::timeout(Duration::from_secs(5), tasks.shutdown())
            .await
            .unwrap();
        assert!(stop.is_cancelled());
    }
}
