use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    STORAGE_CHANGE_CHANNEL_CAPACITY, StorageChangeAudience, StorageChangeBus, StorageChangeEvent,
};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, StorageChangeRuntimeState};

/// Redis topic for cross-instance storage change events, under Drive's product namespace
/// (`com.astercosm.drive`). Together with `config_sync.endpoint`'s logical database number it
/// yields the channel `com:astercosm:drive:storage_events:db<N>`. It stays distinct from the
/// config-reload topic; changing it splits a rolling upgrade into channels that cannot see each
/// other.
const STORAGE_CHANGE_TOPIC: aster_forge_utils::reverse_dns::ReverseDns =
    aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive.storage_events");

#[derive(Debug, Serialize, Deserialize)]
struct StorageChangeTransportMessage {
    origin_runtime_id: String,
    audience: StorageChangeAudience,
    event: StorageChangeEvent,
}

/// Build the storage-change event bus. Cross-instance transport is only attached when the
/// config-sync backend is Redis; otherwise the bus operates in local-only mode.
pub fn build_storage_change_bus(
    config: &aster_forge_config::system::ConfigSyncConfig,
) -> Result<StorageChangeBus> {
    let transport = match config.backend {
        aster_forge_config::system::ConfigSyncBackend::Redis => {
            let bus = aster_forge_events::RedisEventBus::open(
                &config.endpoint,
                "config_sync.endpoint",
                STORAGE_CHANGE_TOPIC,
            )
            .map_err(|error| {
                AsterError::internal_error(format!(
                    "failed to configure cross-instance storage events: {error}"
                ))
            })?;
            Some(bus)
        }
        aster_forge_config::system::ConfigSyncBackend::Disabled => None,
    };
    Ok(StorageChangeBus::from_optional_transport(
        STORAGE_CHANGE_CHANNEL_CAPACITY,
        transport,
    ))
}

pub(super) fn publish_cross_instance<S: StorageChangeRuntimeState>(
    state: &S,
    event: &StorageChangeEvent,
) {
    let Some(bus) = state.storage_change_bus().transport() else {
        return;
    };
    let payload = match encode_transport_message(state.config_sync().runtime_id().as_str(), event) {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(%error, "failed to encode cross-instance storage event");
            return;
        }
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("skip cross-instance storage event publish without Tokio runtime");
        return;
    };
    drop(handle.spawn(async move {
        if let Err(error) = bus.publish(payload).await {
            tracing::warn!(%error, "failed to publish cross-instance storage event");
        }
    }));
}

/// Subscribe to cross-instance storage events until `shutdown` fires. Events published by
/// this runtime are dropped as echo; a disconnect or recovery publishes `SyncRequired` so
/// clients reconcile against authoritative state after a possible gap.
pub async fn run_cross_instance_subscription(
    state: Arc<PrimaryAppState>,
    shutdown: CancellationToken,
) {
    let Some(bus) = state.storage_change_bus.transport() else {
        return;
    };
    let runtime_id = state.config_sync().runtime_id().to_string();
    let observer_state = state.clone();
    let observer = move |observation: aster_forge_events::EventConnectionObservation| {
        tracing::info!(
            state = observation.state.as_label(),
            reconnect_attempt = observation.reconnect_attempt,
            backoff_ms = observation.backoff.as_millis(),
            "cross-instance storage event subscription state changed"
        );
        if requires_authoritative_sync(observation.state) {
            super::publish_local(observer_state.as_ref(), StorageChangeEvent::sync_required());
        }
    };

    bus.run_subscription(
        "storage_change_events",
        shutdown,
        Some(&observer),
        move |payload| {
            let state = state.clone();
            let runtime_id = runtime_id.clone();
            async move {
                match decode_remote_event(&runtime_id, &payload) {
                    Ok(Some(event)) => super::publish_local(state.as_ref(), event),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "failed to parse cross-instance storage event");
                    }
                }
            }
        },
    )
    .await;
}

fn requires_authoritative_sync(state: aster_forge_events::EventConnectionState) -> bool {
    matches!(
        state,
        aster_forge_events::EventConnectionState::Disconnected
            | aster_forge_events::EventConnectionState::Recovered
    )
}

fn encode_transport_message(
    origin_runtime_id: &str,
    event: &StorageChangeEvent,
) -> serde_json::Result<String> {
    serde_json::to_string(&StorageChangeTransportMessage {
        origin_runtime_id: origin_runtime_id.to_string(),
        audience: event.audience,
        event: event.clone(),
    })
}

fn decode_remote_event(
    current_runtime_id: &str,
    payload: &str,
) -> serde_json::Result<Option<StorageChangeEvent>> {
    let message: StorageChangeTransportMessage = serde_json::from_str(payload)?;
    if message.origin_runtime_id == current_runtime_id {
        return Ok(None);
    }
    let mut event = message.event;
    event.audience = message.audience;
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        STORAGE_CHANGE_TOPIC, build_storage_change_bus, decode_remote_event,
        encode_transport_message, requires_authoritative_sync,
    };
    use crate::services::events::storage_change::{StorageChangeEvent, StorageChangeKind};
    use crate::services::workspace::storage::WorkspaceStorageScope;
    use aster_forge_config::system::{ConfigSyncBackend, ConfigSyncConfig};
    use aster_forge_utils::url::CredentialedUrl;

    #[test]
    fn storage_topic_is_under_the_product_namespace_and_off_config_reload() {
        assert_eq!(
            STORAGE_CHANGE_TOPIC.as_str(),
            "com.astercosm.drive.storage_events"
        );
        assert_eq!(
            aster_drive_migration::PRODUCT_NAMESPACE
                .join("storage_events")
                .unwrap(),
            STORAGE_CHANGE_TOPIC
        );
        assert_ne!(
            aster_drive_migration::PRODUCT_NAMESPACE
                .join("config_reload")
                .unwrap(),
            STORAGE_CHANGE_TOPIC
        );
    }

    #[test]
    fn storage_channel_carries_the_endpoint_database() {
        for (endpoint, channel) in [
            (
                "redis://127.0.0.1:6379",
                "com:astercosm:drive:storage_events:db0",
            ),
            (
                "redis://127.0.0.1:6379/2",
                "com:astercosm:drive:storage_events:db2",
            ),
        ] {
            let config = ConfigSyncConfig {
                backend: ConfigSyncBackend::Redis,
                endpoint: endpoint.into(),
            };
            let bus = build_storage_change_bus(&config).expect("valid Redis config");
            assert_eq!(
                bus.transport()
                    .expect("Redis backend should create a transport")
                    .channel(),
                channel,
                "{endpoint}"
            );
        }
    }

    #[test]
    fn subscription_reconciles_at_disconnect_and_after_recovery() {
        use aster_forge_events::EventConnectionState;

        assert!(!requires_authoritative_sync(
            EventConnectionState::Connected
        ));
        assert!(requires_authoritative_sync(
            EventConnectionState::Disconnected
        ));
        assert!(!requires_authoritative_sync(
            EventConnectionState::Reconnecting
        ));
        assert!(requires_authoritative_sync(EventConnectionState::Recovered));
    }

    #[test]
    fn transport_round_trip_preserves_private_audience() {
        let event = StorageChangeEvent::new(
            StorageChangeKind::FolderCreated,
            WorkspaceStorageScope::Personal { user_id: 42 },
            Vec::new(),
            vec![7],
            vec![None],
        );
        let payload = encode_transport_message("runtime-a", &event).unwrap();
        let decoded = decode_remote_event("runtime-b", &payload)
            .unwrap()
            .expect("remote event should be accepted");

        assert!(decoded.is_visible_to(42, &HashSet::new()));
        assert!(!decoded.is_visible_to(41, &HashSet::new()));
        assert_eq!(decoded.kind, StorageChangeKind::FolderCreated);
        assert_eq!(decoded.folder_ids, vec![7]);
    }

    #[test]
    fn transport_round_trip_preserves_team_audience() {
        let event = StorageChangeEvent::new(
            StorageChangeKind::FolderCreated,
            WorkspaceStorageScope::Team {
                team_id: 19,
                actor_user_id: 42,
            },
            Vec::new(),
            vec![7],
            vec![None],
        );
        let payload = encode_transport_message("runtime-a", &event).unwrap();
        let decoded = decode_remote_event("runtime-b", &payload)
            .unwrap()
            .expect("remote event should be accepted");

        let mut memberships = HashSet::new();
        memberships.insert(19);
        assert!(decoded.is_visible_to(42, &memberships));
        assert!(!decoded.is_visible_to(41, &HashSet::new()));
        assert_eq!(decoded.workspace, event.workspace);
        assert_eq!(decoded.folder_ids, vec![7]);
    }

    #[test]
    fn cross_instance_bus_is_disabled_without_redis_backend() {
        let config = ConfigSyncConfig::default();
        let bus = build_storage_change_bus(&config).expect("disabled config should be accepted");
        assert!(!bus.has_transport());
        let mut local = bus.subscribe();
        bus.publish_local(StorageChangeEvent::sync_required())
            .expect("local bus remains available");
        assert_eq!(
            local.try_recv().expect("receive local event").kind,
            StorageChangeKind::SyncRequired
        );

        let config = ConfigSyncConfig {
            backend: ConfigSyncBackend::Disabled,
            ..ConfigSyncConfig::default()
        };
        assert!(
            !build_storage_change_bus(&config)
                .expect("disabled backend should be accepted")
                .has_transport()
        );
    }

    #[test]
    fn cross_instance_bus_builds_for_valid_redis_endpoint() {
        let config = ConfigSyncConfig {
            backend: ConfigSyncBackend::Redis,
            endpoint: "redis://127.0.0.1:6379/0".into(),
        };
        let bus = build_storage_change_bus(&config).expect("valid Redis config should be accepted");
        assert_eq!(
            bus.transport()
                .expect("Redis backend should create a transport")
                .topic()
                .as_str(),
            "com.astercosm.drive.storage_events"
        );
        assert_eq!(
            bus.transport()
                .expect("Redis backend should create a transport")
                .channel(),
            "com:astercosm:drive:storage_events:db0"
        );
    }

    #[test]
    fn cross_instance_bus_rejects_empty_or_invalid_redis_endpoint() {
        for endpoint in ["", "not a redis url"] {
            let config = ConfigSyncConfig {
                backend: ConfigSyncBackend::Redis,
                endpoint: endpoint.into(),
            };
            let error = match build_storage_change_bus(&config) {
                Ok(_) => panic!("invalid Redis endpoint should fail configuration"),
                Err(error) => error,
            };
            assert!(error.to_string().contains("cross-instance storage events"));
        }
    }

    #[test]
    fn cross_instance_bus_builds_with_structured_redis_credentials() {
        let config = ConfigSyncConfig {
            backend: ConfigSyncBackend::Redis,
            endpoint: CredentialedUrl::Credentials {
                base_url: "redis://127.0.0.1:6379/0".to_string(),
                username: Some("raw user".to_string()),
                password: Some("raw#password".to_string()),
            },
        };

        let bus = build_storage_change_bus(&config)
            .expect("structured Redis credentials should configure storage events");
        assert_eq!(
            bus.transport()
                .expect("Redis backend should create a transport")
                .topic()
                .as_str(),
            "com.astercosm.drive.storage_events"
        );
    }

    #[test]
    fn transport_suppresses_self_echo() {
        let event = StorageChangeEvent::sync_required();
        let payload = encode_transport_message("runtime-a", &event).unwrap();

        assert!(
            decode_remote_event("runtime-a", &payload)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn malformed_transport_payload_is_rejected() {
        assert!(decode_remote_event("runtime-a", "not-json").is_err());
    }
}
