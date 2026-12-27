//! 运行时子模块：`tasks`。
//!
//! Forge 的租约调度组运行 Drive 自己的维护任务与各 Forge 领域的 upkeep；产品只注册任务。

use std::future::Future;
use std::time::Duration;

use actix_web::web;
use aster_forge_tasks::{
    BackgroundTaskComponent, BackgroundTasks, LeasedScheduledRuntimeConfig, ScheduledRunOutcome,
    ScheduledRuntimeTaskGroup, ScheduledTask, ScheduledTaskName, TaskRuntimeStatus, UpkeepSettings,
};
use aster_forge_utils::reverse_dns::ReverseDns;
use tokio_util::sync::CancellationToken;

use super::PrimaryAppState;
use crate::config::definitions::Product;

const MAINTENANCE_CLEANUP_JITTER_CAP: Duration = Duration::from_secs(30);
/// 单实例调度组的运行时租约键（反向域名）。
const BACKGROUND_TASK_RUNTIME_LEASE_ID: ReverseDns =
    ReverseDns::new("com.astercosm.drive.background-tasks");
const BACKGROUND_TASK_RUNTIME_LEASE_TTL: Duration = Duration::from_secs(30);
const BACKGROUND_TASK_RUNTIME_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const BACKGROUND_TASK_RUNTIME_LEASE_STANDBY_RETRY_INTERVAL: Duration = Duration::from_secs(5);
const SCHEDULED_TASK_CLAIM_TTL: Duration = Duration::from_secs(120);

const TASK_ARTIFACT_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("task-cleanup");
const UPLOAD_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("upload-cleanup");
const COMPLETED_UPLOAD_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("completed-upload-cleanup");
const BLOB_RECONCILE: ScheduledTaskName = ScheduledTaskName::new("blob-reconcile");
/// Scheduled name of the system health check; the admin overview reads its run status.
pub const SYSTEM_HEALTH_CHECK: ScheduledTaskName = ScheduledTaskName::new("system-health-check");
const TRASH_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("trash-cleanup");
const TEAM_ARCHIVE_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("team-archive-cleanup");
const LOCK_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("lock-cleanup");
const WORKSPACE_ACTIVITY_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("workspace-activity-cleanup");
const WOPI_SESSION_CLEANUP: ScheduledTaskName = ScheduledTaskName::new("wopi-session-cleanup");
const ADMIN_CONTENT_ACCESS_CLEANUP: ScheduledTaskName =
    ScheduledTaskName::new("admin-content-access-cleanup");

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
    let grace = shutdown_grace(state.get_ref());
    let mut tasks =
        build_background_tasks_base(&state.metrics, shutdown_token).with_shutdown_grace(grace);
    let shutdown_token = tasks.shutdown_token();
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

/// Builds the leased scheduled maintenance component and its status, for the role's readiness.
///
/// Only the runtime-lease holder runs the maintenance tasks and the Forge domains' upkeep; a
/// standby reports its readiness through the group's status.
pub(crate) fn scheduled_tasks_component(
    state: web::Data<PrimaryAppState>,
) -> crate::errors::Result<(BackgroundTaskComponent, TaskRuntimeStatus)> {
    let scheduler = leased_scheduler(state.get_ref())?;
    let upkeep = upkeep_settings(state.get_ref());
    let status = scheduler.status();
    let shutdown_grace = shutdown_grace(state.get_ref());
    let component = BackgroundTaskComponent::new(super::components::TASK_SCHEDULER_COMPONENT)
        .spawn(move |stop| {
            tracing::info!(
                shutdown_grace_secs = shutdown_grace.as_secs(),
                "starting leased scheduled runtime tasks"
            );
            let mut tasks = BackgroundTasks::with_shutdown_token_and_grace(stop, shutdown_grace);
            let shutdown_token = tasks.shutdown_token();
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

/// The leased scheduled group over `state`'s stores and this process's runtime id.
fn leased_scheduler(
    state: &PrimaryAppState,
) -> crate::errors::Result<LeasedScheduledRuntimeConfig> {
    leased_scheduler_for(state, state.config_sync().runtime_id().clone())
}

/// The leased scheduled group over `state`'s stores for `owner_id`.
fn leased_scheduler_for(
    state: &PrimaryAppState,
    owner_id: aster_forge_utils::id::RuntimeId,
) -> crate::errors::Result<LeasedScheduledRuntimeConfig> {
    let lease =
        aster_forge_runtime::RuntimeLeaseConfig::new(BACKGROUND_TASK_RUNTIME_LEASE_ID, owner_id)
            .ttl(BACKGROUND_TASK_RUNTIME_LEASE_TTL)
            .renew_interval(BACKGROUND_TASK_RUNTIME_LEASE_RENEW_INTERVAL)
            .standby_retry_interval(BACKGROUND_TASK_RUNTIME_LEASE_STANDBY_RETRY_INTERVAL);
    Ok(LeasedScheduledRuntimeConfig::new(
        aster_drive_migration::PRODUCT_NAMESPACE,
        lease,
        state.runtime_lease_store().clone(),
        state.scheduled_task_store().clone(),
    )
    .claim_ttl(SCHEDULED_TASK_CLAIM_TTL)?)
}

/// Forge domains' upkeep reads its interval and retentions from the live configuration on every
/// run.
fn upkeep_settings(state: &PrimaryAppState) -> UpkeepSettings<Product> {
    UpkeepSettings::new(
        state.runtime_config().values().clone(),
        &crate::config::operations::MAINTENANCE_CLEANUP_INTERVAL_SECS,
    )
}

fn register_scheduled_tasks(
    group: &mut ScheduledRuntimeTaskGroup<'_>,
    state: &web::Data<PrimaryAppState>,
    upkeep: &UpkeepSettings<Product>,
) {
    let jitter = Some(MAINTENANCE_CLEANUP_JITTER_CAP);
    group.register(maintenance(
        state,
        TASK_ARTIFACT_CLEANUP,
        "Task artifact cleanup",
        jitter,
        run_task_artifact_cleanup,
    ));
    group.register(maintenance(
        state,
        UPLOAD_CLEANUP,
        "Upload cleanup",
        jitter,
        run_upload_cleanup,
    ));
    group.register(maintenance(
        state,
        COMPLETED_UPLOAD_CLEANUP,
        "Completed upload cleanup",
        jitter,
        run_completed_upload_cleanup,
    ));
    group.register(maintenance(
        state,
        BLOB_RECONCILE,
        "Blob reconcile",
        None,
        run_blob_reconcile,
    ));
    group.register(maintenance(
        state,
        SYSTEM_HEALTH_CHECK,
        "System health check",
        None,
        run_system_health_check,
    ));
    group.register(maintenance(
        state,
        TRASH_CLEANUP,
        "Trash cleanup",
        jitter,
        run_trash_cleanup,
    ));
    group.register(maintenance(
        state,
        TEAM_ARCHIVE_CLEANUP,
        "Team archive cleanup",
        jitter,
        run_team_archive_cleanup,
    ));
    group.register(maintenance(
        state,
        LOCK_CLEANUP,
        "Lock cleanup",
        jitter,
        run_lock_cleanup,
    ));
    group.register(maintenance(
        state,
        WORKSPACE_ACTIVITY_CLEANUP,
        "Workspace activity cleanup",
        jitter,
        run_workspace_activity_cleanup,
    ));
    group.register(maintenance(
        state,
        WOPI_SESSION_CLEANUP,
        "WOPI session cleanup",
        jitter,
        run_wopi_session_cleanup,
    ));
    group.register(maintenance(
        state,
        ADMIN_CONTENT_ACCESS_CLEANUP,
        "Admin content access cleanup",
        jitter,
        run_admin_content_access_cleanup,
    ));
    group.register(
        state
            .audit_store()
            .upkeep(upkeep, &crate::config::audit::AUDIT_LOG_RETENTION_DAYS),
    );
    group.register(state.mail_outbox_store().upkeep(
        upkeep,
        &crate::config::operations::MAIL_OUTBOX_RETENTION_DAYS,
    ));
    // Ended sessions and pending sign-ins, expired verification links and codes, free allowance
    // slots, unactivated registrations and unfinished account purges (#884). It replaces Drive's
    // auth-session and MFA-flow cleanups; their catalog entries simply stop running.
    group.register(
        state
            .account_kernel()
            .flows()
            .upkeep(state.account_kernel().sessions(), upkeep),
    );
    // Expired external sign-in flows (#884): it replaces the external-auth-flow cleanup, whose
    // catalog entry simply stops running.
    group.register(state.account_kernel().external_stores().upkeep(upkeep));
    group.register(state.task_queue().upkeep(
        group.events(),
        upkeep,
        &crate::config::operations::TASK_RETENTION_DAYS,
    ));
}

/// How long a background group may take to stop: the consumers' drain and cancellation
/// budgets plus five seconds.
fn shutdown_grace(state: &PrimaryAppState) -> Duration {
    let budget = state.config.worker.consumer_config();
    budget
        .drain_timeout
        .saturating_add(budget.cancellation_timeout)
        .saturating_add(Duration::from_secs(5))
}

/// One of the product's maintenance tasks: it runs every maintenance interval (read after each
/// run), with `jitter_cap`.
fn maintenance<Fut>(
    state: &web::Data<PrimaryAppState>,
    name: ScheduledTaskName,
    display_name: &'static str,
    jitter_cap: Option<Duration>,
    body: fn(web::Data<PrimaryAppState>) -> Fut,
) -> ScheduledTask<
    impl Fn() -> Duration + Send + Sync + 'static,
    impl Fn() -> Fut + Send + Sync + 'static,
>
where
    Fut: Future<Output = ScheduledRunOutcome> + Send + 'static,
{
    let interval_state = state.clone();
    let run_state = state.clone();
    ScheduledTask {
        name,
        display_name,
        interval: move || maintenance_cleanup_interval(interval_state.get_ref()),
        jitter_cap,
        run: move || body(run_state.clone()),
    }
}

async fn run_task_artifact_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::task::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired task artifacts");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired task artifacts"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("background task cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "task_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_upload_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::files::upload::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired upload sessions");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired upload sessions"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("upload cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "upload_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_completed_upload_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::ops::maintenance::cleanup_expired_completed_upload_sessions(
        state.get_ref(),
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
            ScheduledRunOutcome::Worked {
                summary: format!(
                    "deleted {} completed sessions ({} broken) and {} file-create idempotencies",
                    stats.completed_sessions_deleted,
                    stats.broken_completed_sessions_deleted,
                    stats.file_create_idempotencies_deleted,
                ),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("completed upload session cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "completed_upload_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_blob_reconcile(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::ops::maintenance::reconcile_blob_state(state.get_ref()).await {
        Ok(stats) if stats.failed_blobs > 0 => {
            tracing::warn!(
                ref_count_fixed = stats.ref_count_fixed,
                orphan_blobs_deleted = stats.orphan_blobs_deleted,
                failed_blobs = stats.failed_blobs,
                "blob reconcile finished with failed blobs"
            );
            ScheduledRunOutcome::Failed {
                code: "blob_reconcile",
                text: format!(
                    "fixed {} ref counts, deleted {} orphan blobs, {} blobs failed and are retried next run",
                    stats.ref_count_fixed, stats.orphan_blobs_deleted, stats.failed_blobs
                ),
            }
        }
        Ok(stats) if stats.ref_count_fixed > 0 || stats.orphan_blobs_deleted > 0 => {
            tracing::info!(
                ref_count_fixed = stats.ref_count_fixed,
                orphan_blobs_deleted = stats.orphan_blobs_deleted,
                "reconciled blob state"
            );
            ScheduledRunOutcome::Worked {
                summary: format!(
                    "fixed {} ref counts, deleted {} orphan blobs",
                    stats.ref_count_fixed, stats.orphan_blobs_deleted
                ),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("blob reconcile failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "blob_reconcile",
                text: error.to_string(),
            }
        }
    }
}

async fn run_system_health_check(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    let report =
        crate::services::ops::health::run_primary_system_health_checks(state.get_ref()).await;
    system_health_outcome(&report)
}

/// The system health check's run: idle when healthy, degraded when degraded, failed when
/// unhealthy; the text names each component that is not healthy.
fn system_health_outcome(report: &aster_forge_runtime::SystemHealthReport) -> ScheduledRunOutcome {
    let text = report.issue_details();
    match report.status() {
        aster_forge_runtime::HealthStatus::Healthy => ScheduledRunOutcome::Idle,
        aster_forge_runtime::HealthStatus::Degraded => ScheduledRunOutcome::Degraded {
            code: "system_health",
            text,
        },
        aster_forge_runtime::HealthStatus::Unhealthy => ScheduledRunOutcome::Failed {
            code: "system_health",
            text,
        },
    }
}

async fn run_trash_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::files::trash::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired trash entries");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired trash entries"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("trash cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "trash_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_team_archive_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::workspace::team::cleanup_expired_archived_teams(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired archived teams");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired archived teams"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("team archive cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "team_archive_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_lock_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::files::lock::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired locks");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired locks"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("lock cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "lock_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_workspace_activity_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::workspace::activity::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired workspace activities");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired workspace activities"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("workspace activity cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "workspace_activity_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_wopi_session_cleanup(state: web::Data<PrimaryAppState>) -> ScheduledRunOutcome {
    match crate::services::preview::wopi::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired WOPI sessions");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired WOPI sessions"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("WOPI session cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "wopi_session_cleanup",
                text: error.to_string(),
            }
        }
    }
}

async fn run_admin_content_access_cleanup(
    state: web::Data<PrimaryAppState>,
) -> ScheduledRunOutcome {
    match crate::services::ops::content_access::cleanup_expired(state.get_ref()).await {
        Ok(count) if count > 0 => {
            tracing::info!("cleaned up {count} expired admin content access grants");
            ScheduledRunOutcome::Worked {
                summary: format!("cleaned up {count} expired admin content access grants"),
            }
        }
        Ok(_) => ScheduledRunOutcome::Idle,
        Err(error) => {
            tracing::warn!("admin content access cleanup failed: {error}");
            ScheduledRunOutcome::Failed {
                code: "admin_content_access_cleanup",
                text: error.to_string(),
            }
        }
    }
}

/// Spawn only follower-safe background tasks.
pub fn spawn_follower_background_tasks(
    state: web::Data<super::FollowerAppState>,
    shutdown_token: CancellationToken,
) -> BackgroundTasks {
    tracing::info!("follower mode enabled; skipping primary-only background tasks");
    let grace = {
        let budget = state.config.worker.consumer_config();
        budget
            .drain_timeout
            .saturating_add(budget.cancellation_timeout)
            .saturating_add(Duration::from_secs(5))
    };
    let mut tasks =
        build_background_tasks_base(&state.metrics, shutdown_token).with_shutdown_grace(grace);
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

fn maintenance_cleanup_interval(state: &PrimaryAppState) -> Duration {
    Duration::from_secs(
        crate::config::operations::maintenance_cleanup_interval_secs(&state.runtime_config),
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
mod tests;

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
        let state = web::Data::new(
            crate::runtime::test_support::primary_state()
                .await
                .follower_view(),
        );
        let stop = CancellationToken::new();
        let tasks = spawn_follower_background_tasks(state, stop.clone());
        tokio::time::timeout(Duration::from_secs(5), tasks.shutdown())
            .await
            .unwrap();
        assert!(stop.is_cancelled());
    }

    #[test]
    fn a_healthy_system_is_an_idle_run() {
        use aster_forge_runtime::{HealthComponentReport, SystemHealthReport};
        let outcome = system_health_outcome(&SystemHealthReport::new(vec![
            HealthComponentReport::healthy(
                aster_forge_runtime::DATABASE_HEALTH_CHECK,
                "database ping succeeded",
            ),
            HealthComponentReport::healthy("cache", "cache health check succeeded"),
        ]));
        assert_eq!(outcome, ScheduledRunOutcome::Idle);
    }

    #[test]
    fn an_unhealthy_system_fails_with_its_verdict() {
        use aster_forge_runtime::{HealthComponentReport, SystemHealthReport};
        let degraded = system_health_outcome(&SystemHealthReport::new(vec![
            HealthComponentReport::healthy(
                aster_forge_runtime::DATABASE_HEALTH_CHECK,
                "database ping succeeded",
            ),
            HealthComponentReport::degraded("cache", "memory fallback active"),
        ]));
        assert!(matches!(
            degraded,
            ScheduledRunOutcome::Degraded {
                code: "system_health",
                ..
            }
        ));
        let unhealthy = system_health_outcome(&SystemHealthReport::new(vec![
            HealthComponentReport::unhealthy("cache", "cache unreachable"),
        ]));
        assert!(matches!(
            unhealthy,
            ScheduledRunOutcome::Failed {
                code: "system_health",
                ..
            }
        ));
    }
}
