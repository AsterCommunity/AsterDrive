use std::sync::Arc;

use sea_orm::DatabaseConnection;

use crate::errors::Result;
use crate::storage::drivers::remote::RemoteDriver;
use aster_drive_model::entities::managed_follower;
use aster_drive_model::types::RemoteNodeTransportMode;

use super::RemoteStorageClient;
use super::tunnel::server::{
    ClusterRemoteTunnelBroker, RemoteTunnelBroker, RemoteTunnelOwnerDirectory, RemoteTunnelRegistry,
};

/// Shared runtime state for the remote node protocol: metric wiring, the
/// follower reverse-tunnel registry, and the cluster tunnel owner directory.
#[derive(Clone)]
pub struct RemoteProtocolRuntime {
    metrics: Arc<parking_lot::RwLock<Option<aster_drive_metrics::SharedMetricsRecorder>>>,
    tunnel_registry: Arc<RemoteTunnelRegistry>,
    tunnel_owner_directory: Arc<parking_lot::RwLock<Option<Arc<RemoteTunnelOwnerDirectory>>>>,
}

impl RemoteProtocolRuntime {
    /// Creates a runtime with no metrics, registry persistence, or owner directory;
    /// wire those up through the setters before serving remote traffic.
    pub fn new() -> Self {
        Self {
            metrics: Arc::new(parking_lot::RwLock::new(None)),
            tunnel_registry: Arc::new(RemoteTunnelRegistry::new()),
            tunnel_owner_directory: Arc::new(parking_lot::RwLock::new(None)),
        }
    }

    /// Installs the metrics recorder used by protocol clients and the tunnel registry.
    pub fn set_metrics(&self, metrics: aster_drive_metrics::SharedMetricsRecorder) {
        self.tunnel_registry.set_metrics(metrics.clone());
        *self.metrics.write() = Some(metrics);
    }

    /// Installs the database the tunnel registry uses to persist handshake and
    /// error state.
    pub fn set_persistence_db(&self, db: DatabaseConnection) {
        self.tunnel_registry.set_persistence_db(db);
    }

    /// Installs the audit writer and runtime config the registry records
    /// connection lifecycle audit entries through.
    pub fn set_audit_runtime(
        &self,
        runtime_config: Arc<crate::config::RuntimeConfig>,
        writer: Arc<aster_forge_audit::AuditWriter>,
    ) {
        self.tunnel_registry
            .set_audit_runtime(runtime_config, writer);
    }

    /// Shared follower connection registry backing both poll and stream transports.
    pub fn tunnel_registry(&self) -> &Arc<RemoteTunnelRegistry> {
        &self.tunnel_registry
    }

    /// Builds the cluster tunnel owner directory from deployment config; a
    /// no-op (leaving it `None`) when the internal proxy is disabled.
    pub fn configure_tunnel_owner_directory(
        &self,
        db: DatabaseConnection,
        deployment: &crate::config::DeploymentConfig,
        runtime_id: aster_forge_utils::id::RuntimeId,
        lease_store: aster_forge_runtime::RuntimeLeaseDbStore,
        clock: aster_forge_db::clock::Clock,
    ) -> Result<()> {
        *self.tunnel_owner_directory.write() = RemoteTunnelOwnerDirectory::from_deployment(
            db,
            deployment,
            runtime_id,
            lease_store,
            clock,
        )?
        .map(Arc::new);
        Ok(())
    }

    /// Cluster owner directory, `None` when unconfigured or the internal proxy
    /// is disabled.
    pub fn tunnel_owner_directory(&self) -> Option<Arc<RemoteTunnelOwnerDirectory>> {
        self.tunnel_owner_directory.read().clone()
    }

    pub(crate) fn tunnel_broker(&self) -> Result<Arc<dyn RemoteTunnelBroker>> {
        Ok(match self.tunnel_owner_directory() {
            Some(directory) => Arc::new(ClusterRemoteTunnelBroker::new(
                self.tunnel_registry.clone(),
                directory,
            )?),
            None => self.tunnel_registry.clone(),
        })
    }

    /// Builds a signed protocol client for one follower, resolving the node's
    /// transport mode (`Auto` falls back to reverse tunnel when no base URL is
    /// set) and attaching the configured metrics recorder.
    pub fn client_for_node(&self, node: &managed_follower::Model) -> Result<RemoteStorageClient> {
        match node.transport_mode {
            RemoteNodeTransportMode::Direct => {
                RemoteStorageClient::new(&node.base_url, &node.access_key, &node.secret_key)
            }
            RemoteNodeTransportMode::ReverseTunnel => {
                RemoteStorageClient::new_reverse_tunnel(node, self.tunnel_broker()?)
            }
            RemoteNodeTransportMode::Auto => {
                if node.base_url.trim().is_empty() {
                    RemoteStorageClient::new_reverse_tunnel(node, self.tunnel_broker()?)
                } else {
                    RemoteStorageClient::new(&node.base_url, &node.access_key, &node.secret_key)
                }
            }
        }
        .map(|client| {
            client.with_metrics(
                self.metrics
                    .read()
                    .clone()
                    .unwrap_or_else(aster_drive_metrics::NoopMetrics::arc),
            )
        })
    }

    /// Builds a remote storage driver for one follower from the given driver
    /// config, wiring in a client created by [`Self::client_for_node`].
    pub(crate) fn driver_for_config(
        &self,
        config: &crate::storage::drivers::remote::RemoteDriverConfig,
        follower: &managed_follower::Model,
    ) -> Result<RemoteDriver> {
        RemoteDriver::new_with_client(config, follower, self.client_for_node(follower)?)
    }
}

impl Default for RemoteProtocolRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_drive_storage::error::StorageErrorKind;
    use aster_drive_storage::traits::driver::DirectDownloadOptions;
    use std::time::Duration;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn build_node(
        transport_mode: RemoteNodeTransportMode,
        base_url: &str,
    ) -> managed_follower::Model {
        let now = chrono::Utc::now();
        managed_follower::Model {
            id: 11,
            name: "runtime-node".to_string(),
            base_url: base_url.to_string(),
            access_key: "runtime-access".to_string(),
            secret_key: "runtime-secret".to_string(),
            is_enabled: true,
            transport_mode,
            last_capabilities: "{}".to_string(),
            last_probe_error: String::new(),
            last_probe_at: None,
            tunnel_runtime_error: String::new(),
            tunnel_last_handshake_at: None,
            binding_revision: 1,
            binding_applied_revision: 0,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn direct_mode_requires_base_url() {
        let runtime = RemoteProtocolRuntime::new();
        let node = build_node(RemoteNodeTransportMode::Direct, "");

        let error = match runtime.client_for_node(&node) {
            Ok(_) => panic!("direct remote transport should require base_url"),
            Err(error) => error,
        };

        assert!(error.message().contains("base_url is required"));
    }

    #[test]
    fn reverse_tunnel_mode_accepts_empty_base_url_and_disables_presigned_urls() {
        let runtime = RemoteProtocolRuntime::new();
        let node = build_node(RemoteNodeTransportMode::ReverseTunnel, "");
        let client = runtime
            .client_for_node(&node)
            .expect("reverse tunnel client should not require base_url");

        let error = client
            .presigned_put_url("object.bin", Duration::from_secs(60))
            .expect_err("reverse tunnel transport should not support presigned PUT URLs");

        assert_eq!(
            error.storage_error_kind(),
            Some(StorageErrorKind::Unsupported)
        );
        assert!(error.message().contains("does not support presigned"));
    }

    #[test]
    fn auto_mode_without_base_url_resolves_to_reverse_tunnel() {
        let runtime = RemoteProtocolRuntime::new();
        let node = build_node(RemoteNodeTransportMode::Auto, "   ");
        let client = runtime
            .client_for_node(&node)
            .expect("auto client without base_url should use reverse tunnel");

        let error = client
            .presigned_url(
                "object.bin",
                Duration::from_secs(60),
                DirectDownloadOptions::default(),
            )
            .expect_err("auto empty base_url should not support direct presigned URLs");

        assert_eq!(
            error.storage_error_kind(),
            Some(StorageErrorKind::Unsupported)
        );
        assert!(error.message().contains("does not support presigned"));
    }

    #[test]
    fn auto_mode_with_base_url_resolves_to_direct_transport() {
        let runtime = RemoteProtocolRuntime::new();
        let node = build_node(
            RemoteNodeTransportMode::Auto,
            "http://storage.example.com/root/",
        );
        let client = runtime
            .client_for_node(&node)
            .expect("auto client with base_url should use direct transport");

        let url = client
            .presigned_put_url("object.bin", Duration::from_secs(60))
            .expect("direct transport should build presigned PUT URL");
        let parsed = reqwest::Url::parse(&url).expect("presigned URL should parse");

        assert_eq!(
            parsed.path(),
            "/root/api/v1/internal/storage/objects/object.bin"
        );
        assert!(parsed.query_pairs().any(|(key, value)| key
            == crate::storage::remote_protocol::PRESIGNED_AUTH_ACCESS_KEY_QUERY
            && value == "runtime-access"));
    }

    #[tokio::test]
    async fn clustered_runtime_constructs_auto_client_without_database_io() {
        let runtime = RemoteProtocolRuntime::new();
        let mut deployment = crate::config::DeploymentConfig::default();
        deployment.profile = crate::config::deployment::DeploymentProfile::Cluster;
        deployment.internal_endpoint = "http://primary-a:3000".into();
        deployment.internal_proxy_secret = "cluster-fixture-key-with-at-least-32-bytes".into();
        // Construction must not claim a lease or perform database I/O.
        let migration_db = crate::runtime::test_support::open_migrated_database().await;
        let forge_stores =
            crate::runtime::test_support::TestForgeStores::connect(&migration_db).await;
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Sqlite).into_connection();
        let observed = db.clone();
        let runtime_id = aster_forge_utils::id::RuntimeId::parse(&format!("runtime-{:032x}", 9))
            .expect("runtime test id should parse");
        runtime
            .configure_tunnel_owner_directory(
                db,
                &deployment,
                runtime_id.clone(),
                forge_stores.runtime_lease_store,
                forge_stores.clock,
            )
            .unwrap();
        assert!(
            observed.into_transaction_log().is_empty(),
            "constructing the tunnel owner directory must not perform database I/O"
        );
        assert_eq!(
            runtime.tunnel_owner_directory().unwrap().runtime_id(),
            runtime_id.as_str()
        );
        let node = build_node(RemoteNodeTransportMode::Auto, "");
        let client = runtime.client_for_node(&node).unwrap();
        let error = client
            .presigned_put_url("object.bin", Duration::from_secs(60))
            .unwrap_err();
        assert_eq!(
            error.storage_error_kind(),
            Some(StorageErrorKind::Unsupported)
        );
    }
}
