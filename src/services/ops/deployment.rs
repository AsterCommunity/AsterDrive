//! Deployment topology checks shared by startup, readiness, and doctor.

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use sea_orm::DatabaseConnection;

use crate::config::Config;
use crate::db::repository::{managed_follower_repo, policy_repo};
use crate::errors::{AsterError, Result};
use aster_drive_model::types::RemoteNodeTransportMode;

/// Topology findings that conflict with the configured deployment profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentTopologyReport {
    /// Enabled remote nodes using reverse tunnel transport while internal
    /// primary proxying is not configured, as `(node ID, node name)` pairs.
    pub reverse_tunnel_nodes: Vec<(i64, String)>,
    /// Storage policies whose connector is instance-local and therefore
    /// incompatible with a shared-runtime profile, as `(policy ID, name)` pairs.
    pub instance_local_storage_policies: Vec<(i64, String)>,
}

impl DeploymentTopologyReport {
    /// `true` when any finding conflicts with the configured deployment profile.
    pub fn has_issues(&self) -> bool {
        !self.reverse_tunnel_nodes.is_empty() || !self.instance_local_storage_policies.is_empty()
    }

    /// Human-readable remediation messages, one per finding category.
    pub fn issue_messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if !self.reverse_tunnel_nodes.is_empty() {
            let nodes = self
                .reverse_tunnel_nodes
                .iter()
                .map(|(id, name)| format!("#{id} ({name})"))
                .collect::<Vec<_>>()
                .join(", ");
            messages.push(format!(
                "this deployment profile has reverse tunnel remote nodes without internal primary proxying: {nodes}; configure internal proxying or use direct transport"
            ));
        }
        if !self.instance_local_storage_policies.is_empty() {
            let policies = self
                .instance_local_storage_policies
                .iter()
                .map(|(id, name)| format!("#{id} ({name})"))
                .collect::<Vec<_>>()
                .join(", ");
            messages.push(format!(
                "this deployment profile has instance-local storage policies: {policies}; use storage shared by every primary"
            ));
        }
        messages
    }
}

pub(crate) fn validate_storage_policy_driver(
    registry: &crate::storage::connectors::StorageConnectorRegistry,
    config: &Config,
    connector_id: &aster_drive_storage::ConnectorId,
) -> Result<()> {
    let descriptor = registry.require_connector(connector_id)?.descriptor();
    if !crate::services::storage_policy::connector_catalog::connector_compatible_with_deployment(
        config,
        &descriptor,
    ) {
        return Err(AsterError::validation_error(format!(
            "this deployment profile requires storage shared by every primary; connector '{}' has deployment scope '{}'",
            connector_id.as_str(),
            descriptor.deployment_scope.as_str()
        )));
    }
    Ok(())
}

/// Rejects reverse tunnel remote nodes on shared-runtime profiles unless every
/// primary has internal proxying configured; disabled nodes are always allowed.
pub fn validate_remote_node_transport(
    config: &Config,
    transport_mode: RemoteNodeTransportMode,
    base_url: &str,
    is_enabled: bool,
) -> Result<()> {
    if config.deployment.requires_shared_runtime()
        && is_enabled
        && transport_mode.resolves_to_reverse_tunnel(base_url)
        && !config.deployment.internal_proxy_enabled()
    {
        return Err(AsterError::validation_error(
            "cluster reverse tunnel requires deployment.internal_endpoint and deployment.internal_proxy_secret on every primary",
        ));
    }
    Ok(())
}

pub(crate) async fn inspect_primary_topology(
    registry: &crate::storage::connectors::StorageConnectorRegistry,
    db: &DatabaseConnection,
    config: &Config,
) -> Result<DeploymentTopologyReport> {
    if !config.deployment.requires_shared_runtime() {
        return Ok(DeploymentTopologyReport::default());
    }

    let reverse_tunnel_nodes = if config.deployment.internal_proxy_enabled() {
        Vec::new()
    } else {
        managed_follower_repo::find_all(db)
            .await?
            .into_iter()
            .filter(|node| {
                node.is_enabled
                    && node
                        .transport_mode
                        .resolves_to_reverse_tunnel(&node.base_url)
            })
            .map(|node| (node.id, node.name))
            .collect()
    };

    let mut instance_local_storage_policies = Vec::new();
    for policy in policy_repo::find_all(db).await? {
        let descriptor = registry.require_policy(&policy)?.descriptor();
        if !crate::services::storage_policy::connector_catalog::connector_compatible_with_deployment(
            config,
            &descriptor,
        ) {
            instance_local_storage_policies.push((policy.id, policy.name));
        }
    }

    Ok(DeploymentTopologyReport {
        reverse_tunnel_nodes,
        instance_local_storage_policies,
    })
}

pub(crate) async fn validate_primary_topology(
    registry: &crate::storage::connectors::StorageConnectorRegistry,
    db: &DatabaseConnection,
    config: &Config,
) -> Result<()> {
    let report = inspect_primary_topology(registry, db, config).await?;
    if !report.has_issues() {
        return Ok(());
    }

    Err(AsterError::config_error(format!(
        "deployment profile '{}' is not compatible with the current primary topology: {}",
        config.deployment.profile.as_str(),
        report.issue_messages().join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::{
        DeploymentTopologyReport, inspect_primary_topology, validate_primary_topology,
        validate_remote_node_transport, validate_storage_policy_driver,
    };
    use crate::config::{Config, DeploymentProfile};
    use aster_drive_migration::Migrator;
    use aster_drive_model::entities::managed_follower;
    use aster_drive_model::types::RemoteNodeTransportMode;
    use sea_orm::{ActiveModelTrait, Set};

    async fn setup_db() -> sea_orm::DatabaseConnection {
        let db = crate::db::connect_with_metrics(
            &crate::config::DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("deployment topology test database should connect");
        Migrator::up(&db, None)
            .await
            .expect("deployment topology test migrations should run");
        db
    }

    #[test]
    fn topology_report_describes_reverse_tunnel_and_local_storage_issues() {
        let report = DeploymentTopologyReport {
            reverse_tunnel_nodes: vec![(7, "follower-a".to_string())],
            instance_local_storage_policies: vec![(3, "local-default".to_string())],
        };

        let messages = report.issue_messages();
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("#7 (follower-a)"));
        assert!(messages[1].contains("#3 (local-default)"));
    }

    #[test]
    fn cluster_write_guards_accept_deployment_managed_storage_and_check_reverse_tunnel() {
        let mut config = Config::default();
        config.deployment.profile = DeploymentProfile::Cluster;
        let connectors = crate::storage::connectors::builtin_storage_connector_registry()
            .expect("built-in connector registry");

        validate_storage_policy_driver(
            &connectors,
            &config,
            &aster_drive_storage::ConnectorId::new("asterdrive.storage.local"),
        )
        .expect("cluster profile should accept deployment-managed filesystem storage");
        for connector_id in [
            "asterdrive.storage.s3",
            "asterdrive.storage.alibaba_oss",
            "asterdrive.storage.sftp",
            "asterdrive.storage.azure_blob",
            "asterdrive.storage.tencent_cos",
            "asterdrive.storage.remote",
            "asterdrive.storage.onedrive",
        ] {
            let connector_id = aster_drive_storage::ConnectorId::parse(connector_id)
                .expect("built-in connector id should be valid");
            validate_storage_policy_driver(&connectors, &config, &connector_id).unwrap_or_else(
                |error| panic!("cluster profile rejected shared connector {connector_id}: {error}"),
            );
        }
        assert!(
            validate_remote_node_transport(
                &config,
                RemoteNodeTransportMode::ReverseTunnel,
                "",
                true,
            )
            .is_err()
        );
        validate_remote_node_transport(&config, RemoteNodeTransportMode::ReverseTunnel, "", false)
            .expect("disabled reverse tunnel nodes may remain configured");

        config.deployment.internal_endpoint = "http://primary-a:3000".to_string();
        config.deployment.internal_proxy_secret =
            "cluster-secret-for-tests-at-least-32-bytes".to_string();
        validate_remote_node_transport(&config, RemoteNodeTransportMode::ReverseTunnel, "", true)
            .expect("configured cluster proxy should accept reverse tunnel nodes");
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn cluster_topology_detects_enabled_reverse_tunnel_nodes() {
        let db = setup_db().await;
        let now = chrono::Utc::now();
        managed_follower::ActiveModel {
            name: Set("follower-a".to_string()),
            base_url: Set(String::new()),
            access_key: Set("access".to_string()),
            secret_key: Set("secret".to_string()),
            is_enabled: Set(true),
            transport_mode: Set(RemoteNodeTransportMode::ReverseTunnel),
            last_capabilities: Set("{}".to_string()),
            last_probe_error: Set(String::new()),
            last_probe_at: Set(None),
            tunnel_runtime_error: Set(String::new()),
            tunnel_last_handshake_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .expect("reverse tunnel node should insert");

        let mut config = Config::default();
        config.deployment.profile = DeploymentProfile::Cluster;
        let connectors = crate::storage::connectors::builtin_storage_connector_registry()
            .expect("built-in connector registry");

        let report = inspect_primary_topology(&connectors, &db, &config)
            .await
            .expect("cluster topology should be inspectable");
        assert_eq!(
            report.reverse_tunnel_nodes,
            vec![(1, "follower-a".to_string())]
        );
        assert!(
            validate_primary_topology(&connectors, &db, &config)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn single_profile_skips_cluster_topology_restrictions() {
        let db = setup_db().await;
        let config = Config::default();
        let connectors = crate::storage::connectors::builtin_storage_connector_registry()
            .expect("built-in connector registry");

        let report = inspect_primary_topology(&connectors, &db, &config)
            .await
            .expect("single profile topology should be inspectable");
        assert!(!report.has_issues());
        validate_primary_topology(&connectors, &db, &config)
            .await
            .expect("single profile should retain current topology support");
    }
}
