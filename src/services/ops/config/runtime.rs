//! Cross-process synchronization for runtime system configuration.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_config::{
    ConfigCheck, ConfigReloadObservation, ConfigSyncConnectionObservation, ConfigSyncRuntime,
    RuntimeConfigChange,
};
use tokio_util::sync::CancellationToken;

use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;

pub const STORAGE_TOPOLOGY_RELOAD_KEY: &str = "__aster_drive.storage_topology";
pub(crate) const USER_POLICY_GROUP_RELOAD_KEY_PREFIX: &str = "__aster_drive.user_policy_group.";
// Redis pub/sub is a prompt reload hint, not durable delivery. Every enabled
// instance independently repairs missed placement/assignment hints off the hot path.
const POLICY_SNAPSHOT_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const RELOAD_PUBLISH_ATTEMPTS: u32 = 3;
const RELOAD_PUBLISH_INITIAL_DELAY: Duration = Duration::from_millis(50);
const RELOAD_PUBLISH_MAX_DELAY: Duration = Duration::from_millis(200);

pub async fn reconcile_storage_topology(state: &impl SharedRuntimeState) -> Result<()> {
    state.driver_registry().invalidate_all();
    match state.config().server.start_mode {
        crate::config::node_mode::NodeRuntimeMode::Primary => {
            state
                .driver_registry()
                .reload_primary_state(
                    &crate::services::storage_policy::credential::OauthCredentialPersistence::of(
                        state,
                    ),
                    state.config(),
                )
                .await?;
        }
        crate::config::node_mode::NodeRuntimeMode::Follower => {
            state
                .driver_registry()
                .reload_follower_state(state.writer_db())
                .await?;
        }
    }
    state
        .driver_registry()
        .reload_policy_snapshot(state.policy_snapshot(), state.writer_db())
        .await?;
    state.driver_registry().invalidate_all();
    super::system::invalidate_all_dependent_public_config_caches();
    Ok(())
}

pub async fn publish_storage_topology_reload_after_commit(
    state: &impl SharedRuntimeState,
    mutation: &'static str,
    entity_kind: &'static str,
    entity_id: i64,
) {
    publish_reload_after_commit(
        mutation,
        entity_kind,
        entity_id,
        "storage_topology",
        || async {
            state
                .config_sync()
                .publish_reload(
                    [STORAGE_TOPOLOGY_RELOAD_KEY],
                    aster_forge_config::ConfigNotificationSource::Other(
                        "storage_topology".to_string(),
                    ),
                )
                .await
                .map_err(map_config_core_error)
        },
    )
    .await;
}

async fn publish_reload_after_commit<F, Fut>(
    mutation: &'static str,
    entity_kind: &'static str,
    entity_id: i64,
    reload_kind: &'static str,
    mut publish: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut last_error = None;
    for attempt in 0..RELOAD_PUBLISH_ATTEMPTS {
        match publish().await {
            Ok(()) => return,
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < RELOAD_PUBLISH_ATTEMPTS {
            let delay = aster_forge_utils::backoff::cap_delay(
                aster_forge_utils::backoff::exponential_delay(
                    RELOAD_PUBLISH_INITIAL_DELAY,
                    attempt,
                ),
                RELOAD_PUBLISH_MAX_DELAY,
            );
            tokio::time::sleep(delay).await;
        }
    }

    let Some(error) = last_error else {
        return;
    };
    tracing::warn!(
        mutation,
        entity_kind,
        entity_id,
        reload_kind,
        attempts = RELOAD_PUBLISH_ATTEMPTS,
        %error,
        "authoritative mutation committed but cross-instance reload notification failed"
    );
}

pub async fn publish_user_policy_group_reload(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<()> {
    state
        .config_sync()
        .publish_reload(
            [format!("{USER_POLICY_GROUP_RELOAD_KEY_PREFIX}{user_id}")],
            aster_forge_config::ConfigNotificationSource::Other("user_policy_group".to_string()),
        )
        .await
        .map_err(map_config_core_error)
}

pub async fn publish_user_policy_group_reload_after_commit(
    state: &impl SharedRuntimeState,
    mutation: &'static str,
    user_id: i64,
) {
    publish_reload_after_commit(
        mutation,
        "user_policy_group",
        user_id,
        "user_policy_group",
        || publish_user_policy_group_reload(state, user_id),
    )
    .await;
}

async fn reconcile_user_policy_groups(
    state: &impl SharedRuntimeState,
    keys: &[String],
) -> Result<()> {
    for key in keys {
        let Some(user_id) = key
            .strip_prefix(USER_POLICY_GROUP_RELOAD_KEY_PREFIX)
            .and_then(|value| value.parse::<i64>().ok())
        else {
            continue;
        };
        refresh_user_policy_group(state, user_id).await?;
    }
    Ok(())
}

/// Re-reads one user's policy group assignment from the writer into the local
/// policy snapshot; a deleted user or a cleared assignment removes the entry.
pub(crate) async fn refresh_user_policy_group(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<()> {
    match crate::db::repository::user_repo::find_by_id(state.writer_db(), user_id).await {
        Ok(user) => match user.policy_group_id {
            Some(group_id) => state
                .policy_snapshot()
                .set_user_policy_group(user_id, group_id),
            None => state.policy_snapshot().remove_user_policy_group(user_id),
        },
        Err(crate::errors::AsterError::RecordNotFound(_)) => {
            state.policy_snapshot().remove_user_policy_group(user_id);
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// Run notification reloads and periodic writer-backed snapshot reconciliation until shutdown.
/// Recover missed publish hints off the upload hot path while preserving the owned audit writer and drivers.
pub async fn run_config_reload_subscription<S>(
    state: Arc<S>,
    runtime: ConfigSyncRuntime,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: SharedRuntimeState + Send + Sync + 'static,
{
    if !runtime.enabled() {
        shutdown.cancelled().await;
        return Ok(());
    }
    let periodic_state = state.clone();
    let metrics = state.metrics().clone();
    let reload_observer = move |observation: ConfigReloadObservation| {
        metrics.record_config_reload(
            observation.source,
            observation.decision.as_label(),
            observation.status,
            observation.changed_keys,
            observation.duration_seconds,
        );
    };
    let connection_metrics = state.metrics().forge_recorder();
    let connection_observer = move |observation: ConfigSyncConnectionObservation| {
        connection_metrics.record_application_event(
            "config_sync",
            observation.state.as_label(),
            "ok",
        );
    };
    let reconcile_state = state.clone();
    let check_state = state.clone();

    let subscription = runtime
        .reload_subscription(
            ConfigCheck {
                store: &check_state.forge_stores().system_config,
                cache: check_state.runtime_config().values(),
            },
            move || {
                let state = reconcile_state.clone();
                async move {
                    tracing::debug!(
                        "reconciling runtime config after config sync subscription connected"
                    );
                    state
                        .runtime_config()
                        .reload(&state.forge_stores().system_config)
                        .await
                        .map_err(aster_forge_config::ConfigCoreError::store)?;
                    reconcile_storage_topology(state.as_ref())
                        .await
                        .map_err(aster_forge_config::ConfigCoreError::store)?;
                    super::system::invalidate_all_dependent_public_config_caches();
                    Ok(())
                }
            },
            move |message| {
                let state = state.clone();
                async move {
                    tracing::debug!(
                        keys = ?message.keys,
                        origin_runtime_id = %message.origin_runtime_id,
                        "reloading runtime config after remote config sync notification"
                    );
                    let changes = state
                        .runtime_config()
                        .reload(&state.forge_stores().system_config)
                        .await
                        .map_err(aster_forge_config::ConfigCoreError::store)?;
                    // The reload also applies changes whose own notification was lost, so the
                    // message keys do not say what changed.
                    for change in &changes {
                        super::system::invalidate_dependent_public_config_caches(match change {
                            RuntimeConfigChange::Upserted(config) => &config.key,
                            RuntimeConfigChange::Removed(key) => key,
                        });
                    }
                    if message
                        .keys
                        .iter()
                        .any(|key| key == STORAGE_TOPOLOGY_RELOAD_KEY)
                    {
                        reconcile_storage_topology(state.as_ref())
                            .await
                            .map_err(aster_forge_config::ConfigCoreError::store)?;
                    }
                    reconcile_user_policy_groups(state.as_ref(), &message.keys)
                        .await
                        .map_err(aster_forge_config::ConfigCoreError::store)?;
                    Ok(())
                }
            },
        )
        .reload_observer(&reload_observer)
        .connection_observer(&connection_observer)
        .run(shutdown.clone());
    let periodic_reconciliation = async move {
        let mut reconcile_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + POLICY_SNAPSHOT_RECONCILE_INTERVAL,
            POLICY_SNAPSHOT_RECONCILE_INTERVAL,
        );
        reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            reconcile_tick.tick().await;
            // Refresh the immutable routing snapshot only. Do not tear down
            // cached drivers or reload/decrypt credentials on every timer tick.
            if let Err(error) = periodic_state
                .driver_registry()
                .reload_policy_snapshot(
                    periodic_state.policy_snapshot(),
                    periodic_state.writer_db(),
                )
                .await
            {
                tracing::warn!(error = %error,
                    "periodic storage policy snapshot reconciliation failed; retrying next interval");
            }
        }
    };
    // Poll both futures while either is awaiting DB I/O. Pausing the subscriber
    // during a timer reload could retain the only SQLite pool connection.
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Ok(()),
        result = subscription => result.map_err(map_config_core_error),
        () = periodic_reconciliation => Ok(()),
    }
}

pub(crate) fn map_config_core_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    AsterError::internal_error(format!("config sync failed: {error}"))
}

#[cfg(test)]
mod tests;
