//! Cross-process synchronization for runtime system configuration.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aster_forge_config::system::{ConfigCheck, ConfigReloadObservation, ConfigSyncRuntime};
use aster_forge_events::EventConnectionObservation;
use aster_forge_utils::reverse_dns::ReverseDns;
use tokio_util::sync::CancellationToken;

use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;

/// The product reverse-DNS namespace for the config-sync channel and runtime id.
pub const CONFIG_RELOAD_NAMESPACE: ReverseDns = ReverseDns::new("com.astercosm.drive");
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
                .publish_reload([STORAGE_TOPOLOGY_RELOAD_KEY])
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
        if attempt.saturating_add(1) < RELOAD_PUBLISH_ATTEMPTS {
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
        .publish_reload([format!("{USER_POLICY_GROUP_RELOAD_KEY_PREFIX}{user_id}")])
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
/// A concurrent newer snapshot write or full reload invalidates this read, so
/// the assignment is read again instead of overwriting newer state.
pub(crate) async fn refresh_user_policy_group(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<()> {
    loop {
        let revision = state.policy_snapshot().user_policy_group_revision(user_id);
        let assignment = match crate::db::repository::user_repo::find_by_id(
            state.writer_db(),
            state.account_store(),
            user_id,
        )
        .await
        {
            Ok(user) => user.policy_group_id,
            Err(crate::errors::AsterError::RecordNotFound(_)) => None,
            Err(error) => return Err(error),
        };
        aster_forge_db::pause_point!("user_policy_group.refresh.before_publish");
        if state
            .policy_snapshot()
            .replace_user_policy_group_if_current(user_id, revision, assignment)
        {
            return Ok(());
        }
    }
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
            observation.source.as_label(),
            observation.decision.as_label(),
            observation.status.as_label(),
            observation.changed_keys,
            observation.duration_seconds,
        );
    };
    let connection_metrics = state.metrics().forge_recorder();
    let connection_observer = move |observation: EventConnectionObservation| {
        connection_metrics.record_application_event(
            "config_sync",
            observation.state.as_label(),
            "ok",
        );
    };
    let reconcile_state = Arc::clone(&state);
    let notify_state = Arc::clone(&state);
    let store = state.system_config();
    let runtime_config = Arc::clone(state.runtime_config());

    let subscription = runtime
        .reload_subscription(
            ConfigCheck {
                store,
                cache: runtime_config.values(),
            },
            move || {
                let state = Arc::clone(&reconcile_state);
                async move {
                    state
                        .runtime_config()
                        .reload(state.system_config())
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
                let state = Arc::clone(&notify_state);
                async move {
                    tracing::debug!(
                        keys = ?message.keys,
                        origin_runtime_id = %message.origin_runtime_id,
                        "reloading runtime config after remote config sync notification"
                    );
                    state
                        .runtime_config()
                        .reload(state.system_config())
                        .await
                        .map_err(aster_forge_config::ConfigCoreError::store)?;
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
                    if message.keys.is_empty() {
                        super::system::invalidate_all_dependent_public_config_caches();
                    } else {
                        for key in &message.keys {
                            super::system::invalidate_dependent_public_config_caches(key);
                        }
                    }
                    Ok(())
                }
            },
        )
        .reload_observer(&reload_observer)
        .connection_observer(&connection_observer);
    let periodic_reconciliation = async move {
        let mut reconcile_tick = tokio::time::interval_at(
            tokio::time::Instant::now()
                .checked_add(POLICY_SNAPSHOT_RECONCILE_INTERVAL)
                .unwrap_or_else(tokio::time::Instant::now),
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
        result = subscription.run(shutdown.clone()) => result.map_err(map_config_core_error),
        () = periodic_reconciliation => Ok(()),
    }
}

pub(crate) fn map_config_core_error(error: aster_forge_config::ConfigCoreError) -> AsterError {
    if matches!(&error, aster_forge_config::ConfigCoreError::Notification(_)) {
        return AsterError::from(error);
    }
    AsterError::internal_error(format!("config sync failed: {error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use aster_forge_config::system::{ConfigSyncBackend, ConfigSyncConfig, ConfigSyncRuntime};
    use aster_forge_utils::id::RuntimeId;
    use aster_forge_utils::url::CredentialedUrl;

    #[test]
    fn config_sync_settings_are_disabled_by_default() {
        let runtime = aster_forge_config::system::build_config_sync_runtime(
            &ConfigSyncConfig::default(),
            super::CONFIG_RELOAD_NAMESPACE,
            RuntimeId::generate(),
        )
        .expect("default config sync should be valid");

        assert!(!runtime.enabled());
        assert_eq!(runtime.namespace(), &super::CONFIG_RELOAD_NAMESPACE);
        assert!(!runtime.runtime_id().to_string().is_empty());
    }

    #[test]
    fn redis_config_sync_requires_endpoint() {
        let result = aster_forge_config::system::build_config_sync_runtime(
            &ConfigSyncConfig {
                backend: ConfigSyncBackend::Redis,
                endpoint: CredentialedUrl::default(),
            },
            super::CONFIG_RELOAD_NAMESPACE,
            RuntimeId::generate(),
        );
        let Err(error) = result else {
            panic!("redis config sync without endpoint should fail");
        };
        let mut chain = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            chain.push_str(": ");
            chain.push_str(&cause.to_string());
            source = cause.source();
        }
        assert!(chain.contains("config_sync.endpoint"), "{chain}");
    }

    #[tokio::test]
    async fn post_commit_notification_retries_until_publish_succeeds() {
        let attempts = AtomicU32::new(0);
        super::publish_reload_after_commit("create", "user_policy_group", 7, "test", || async {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            if attempt < 2 {
                Err(crate::errors::AsterError::internal_error(
                    "transient publish failure",
                ))
            } else {
                Ok(())
            }
        })
        .await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn post_commit_notification_stops_after_bounded_failures() {
        let attempts = AtomicU32::new(0);
        super::publish_reload_after_commit("delete", "user_policy_group", 7, "test", || async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(crate::errors::AsterError::internal_error(
                "persistent publish failure",
            ))
        })
        .await;
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            super::RELOAD_PUBLISH_ATTEMPTS
        );
    }

    #[tokio::test]
    async fn config_core_notification_outage_maps_to_retryable_503() {
        use aster_forge_config::system::ConfigChangeNotifier as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let notifier = aster_forge_config::system::RedisConfigChangeNotifier::open(
            &CredentialedUrl::Credentials {
                base_url: format!("redis://127.0.0.1:{port}/0"),
                username: None,
                password: None,
            },
            "config_sync.endpoint",
            super::CONFIG_RELOAD_NAMESPACE,
        )
        .unwrap();
        let Err(error) = notifier.subscribe().await else {
            panic!("nothing listens on port {port}");
        };
        let error = super::map_config_core_error(error);

        assert_eq!(error.code(), "E070");
        assert_eq!(
            error.http_status(),
            actix_web::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(error.api_error_info().retryable);
    }

    #[test]
    fn disabled_runtime_still_has_a_namespace() {
        let runtime =
            ConfigSyncRuntime::disabled(super::CONFIG_RELOAD_NAMESPACE, RuntimeId::generate());
        assert!(!runtime.enabled());
    }
}
