//! 后台任务 dispatcher。
//!
//! 这层负责从数据库认领可执行任务、按并发上限驱动执行，并在 lease 丢失时
//! 阻止旧 worker 继续把状态写回数据库。

mod claim;
mod consumer;
pub(crate) use consumer::{consumer_statuses, spawn_consumers};
mod execute;
mod lane;
mod maintenance;
#[cfg(test)]
mod tests;

use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::errors::Result;
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use aster_forge_tasks::DispatchStats;

use claim::claim_due_for_lane;
use execute::run_claimed_tasks;
pub(in crate::services::task) use lane::TaskLane;
use lane::{TASK_LANES, TaskLaneConfig, task_lane_configs};

use super::{
    TASK_DRAIN_MAX_ROUNDS, TASK_HEARTBEAT_INTERVAL, TASK_LEASE_TTL, task_expiration_from,
    truncate_error,
};

pub use maintenance::{cleanup_expired, drain};

/// Claims and executes all currently due background tasks across every lane.
///
/// Runs a single dispatch pass with a fresh cancellation token, so it never
/// stops early on shutdown; use `dispatch_due_with_shutdown` when the pass
/// must honor a shutdown signal.
pub async fn dispatch_due(state: &PrimaryAppState) -> Result<DispatchStats> {
    dispatch_due_with_shutdown(state, CancellationToken::new()).await
}

pub(crate) async fn dispatch_due_with_shutdown(
    state: &PrimaryAppState,
    shutdown_token: CancellationToken,
) -> Result<DispatchStats> {
    let mut stats = DispatchStats::default();
    let lane_results = stream::iter(
        task_lane_configs(state)
            .into_iter()
            .map(|lane_config| dispatch_lane(state, lane_config, shutdown_token.clone())),
    )
    .buffer_unordered(TASK_LANES.len())
    .collect::<Vec<_>>()
    .await;
    let mut first_error = None;

    for result in lane_results {
        match result {
            Ok(lane_stats) => stats.add(lane_stats),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    refresh_pending_metric(state).await;

    if let Some(first_error) = first_error {
        tracing::warn!(
            stats = ?stats,
            error_code = first_error.api_error_code().as_str(),
            "partial background task dispatch results due to lane error"
        );
        return Err(first_error);
    }

    Ok(stats)
}

async fn refresh_pending_metric(state: &impl SharedRuntimeState) {
    if !state.metrics().enabled() {
        return;
    }
    match crate::db::repository::background_task_repo::count_pending_or_retry(state.writer_db())
        .await
    {
        Ok(pending) => {
            state.metrics().set_background_tasks_pending(pending);
            match crate::db::repository::background_task_repo::oldest_pending_age_seconds(
                state.writer_db(),
                state.forge_stores().clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
                )?,
            )
            .await
            {
                Ok(age) => state
                    .metrics()
                    .forge_recorder()
                    .set_background_tasks_oldest_age_seconds(age),
                Err(error) => tracing::warn!(
                    error_code = error.api_error_code().as_str(),
                    "failed to sample oldest pending task age"
                ),
            }
            state.metrics().snapshot_status(
                "tasks",
                true,
                state
                    .forge_stores()
                    .clock
                    .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a background task transaction",
                    ))?
                    .timestamp() as f64,
            );
        }
        Err(error) => {
            state.metrics().snapshot_status("tasks", false, 0.0);
            tracing::warn!(
                error_code = error.api_error_code().as_str(),
                "failed to refresh background task pending metric"
            );
        }
    }
}

async fn dispatch_lane(
    state: &PrimaryAppState,
    lane_config: TaskLaneConfig,
    shutdown_token: CancellationToken,
) -> Result<DispatchStats> {
    let mut total = DispatchStats::default();

    {
        if shutdown_token.is_cancelled() {
            return Ok(total);
        }

        let claimed_tasks = claim_due_for_lane(state, lane_config, lane_config.limit).await?;
        if claimed_tasks.is_empty() {
            return Ok(total);
        }

        let claimed = claimed_tasks.len();
        total.claimed += claimed;
        total.add(run_claimed_tasks(state, claimed_tasks, shutdown_token.clone()).await?);
    }

    Ok(total)
}
