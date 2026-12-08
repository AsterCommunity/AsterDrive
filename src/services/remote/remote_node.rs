//! 服务模块：`remote::remote_node`。

use crate::api::api_error_code::ApiErrorCode;
use crate::api::pagination::AdminRemoteNodeSortBy;
use crate::db::repository::{follower_enrollment_session_repo, managed_follower_repo, policy_repo};
use crate::errors::{
    AsterError, Result, precondition_failed_with_code, validation_error_with_code,
};
use crate::runtime::RemoteProtocolRuntimeState;
use crate::services::remote::capability::RemoteCapabilityResolver;
use crate::storage::remote_protocol::{
    RemoteBindingDesiredState, RemoteBindingSyncRequest, RemoteStorageCapabilities,
    RemoteStorageClient, normalize_remote_base_url,
};
use aster_drive_model::entities::{follower_enrollment_session, managed_follower};
use aster_drive_model::types::{
    RemoteDownloadStrategy, RemoteNodeTransportMode, RemoteUploadStrategy,
};
use aster_drive_storage::StorageErrorKind;
use aster_forge_api::load_offset_page;
use aster_forge_api::{OffsetPage, SortOrder};
use chrono::Utc;
use futures::{StreamExt, stream};
use sea_orm::{ActiveModelTrait, DbErr, Set};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

const REMOTE_BINDING_SYNC_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_NODE_HEALTH_TEST_CONCURRENCY: usize = 4;
/// Error message used when a remote-node operation runs before enrollment completed.
pub const REMOTE_NODE_ENROLLMENT_REQUIRED_MESSAGE: &str =
    "remote node enrollment must be completed before accessing the remote follower";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
#[serde(rename_all = "snake_case")]
/// Lifecycle of the master-driven enrollment flow for a remote node,
/// derived from its latest follower enrollment session.
pub enum RemoteNodeEnrollmentStatus {
    /// No enrollment session exists, or the latest one was invalidated.
    NotStarted,
    /// A session exists but has not been redeemed within its TTL.
    Pending,
    /// The follower redeemed the token but has not acked yet.
    Redeemed,
    /// The follower acked; enrollment is finished and cannot run again.
    Completed,
    /// The latest session expired without being redeemed.
    Expired,
}

/// Master-side view of a remote node for administration: identity and
/// transport configuration, enrollment lifecycle state, latest capability
/// probe result, and reverse-tunnel telemetry.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct RemoteNodeInfo {
    /// Stable database identifier of the remote node.
    pub id: i64,
    /// Administrative display name.
    pub name: String,
    /// Direct transport base URL, or empty when reverse tunnel is selected.
    pub base_url: String,
    /// Configured transport choice; `auto` is resolved from `base_url` at runtime.
    pub transport_mode: RemoteNodeTransportMode,
    /// Whether the remote node is enabled for administration and transport.
    pub is_enabled: bool,
    /// Current enrollment lifecycle state.
    pub enrollment_status: RemoteNodeEnrollmentStatus,
    /// Result of the most recent explicit capability probe or connection test.
    pub last_probe_error: String,
    /// Capabilities returned by the most recent explicit probe.
    pub capabilities: RemoteStorageCapabilities,
    /// Timestamp of the most recent explicit capability probe.
    pub last_probe_at: Option<chrono::DateTime<Utc>>,
    /// Runtime reverse-tunnel health telemetry, separate from probe state above.
    pub tunnel: crate::storage::remote_protocol::tunnel::server::RemoteTunnelInfo,
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    /// Time at which the remote node was created.
    pub created_at: chrono::DateTime<Utc>,
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    /// Time of the latest administrative remote-node change.
    pub updated_at: chrono::DateTime<Utc>,
}

impl RemoteNodeInfo {
    fn from_model<S: RemoteProtocolRuntimeState>(
        state: &S,
        model: managed_follower::Model,
        enrollment_status: RemoteNodeEnrollmentStatus,
    ) -> Self {
        Self {
            id: model.id,
            name: model.name.clone(),
            base_url: model.base_url.clone(),
            transport_mode: model.transport_mode,
            is_enabled: model.is_enabled,
            enrollment_status,
            last_probe_error: model.last_probe_error.clone(),
            capabilities: parse_capabilities(&model.last_capabilities),
            last_probe_at: model.last_probe_at,
            tunnel: crate::storage::remote_protocol::tunnel::server::tunnel_info_for_node(
                state, &model,
            ),
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

/// Input for registering a remote node on the master; credentials are
/// generated server-side and are not part of the input.
#[derive(Debug, Clone)]
pub struct CreateRemoteNodeInput {
    /// Administrative display name; unique across remote nodes.
    pub name: String,
    /// Direct transport base URL; ignored (normalized to empty) for
    /// reverse-tunnel nodes.
    pub base_url: String,
    /// Configured transport choice; `auto` resolves against `base_url`.
    pub transport_mode: RemoteNodeTransportMode,
    /// Whether the node participates in administration and transport.
    pub is_enabled: bool,
}

/// Partial update for a remote node: fields left as `None` keep their
/// current value. Changing name, enabled state, or the resolved transport
/// bumps the node's binding revision so followers pick up the new state.
#[derive(Debug, Clone, Default)]
pub struct UpdateRemoteNodeInput {
    /// New display name; blank values are rejected.
    pub name: Option<String>,
    /// New direct transport base URL.
    pub base_url: Option<String>,
    /// New transport selection.
    pub transport_mode: Option<RemoteNodeTransportMode>,
    /// New enabled state.
    pub is_enabled: Option<bool>,
}

/// Credentials for probing a remote node before it is registered (or after
/// manual edits): the caller supplies the base URL and internal keypair
/// directly instead of using the stored record.
#[derive(Debug, Clone)]
pub struct TestRemoteNodeInput {
    /// Direct transport base URL to probe.
    pub base_url: String,
    /// Internal access key presented to the follower.
    pub access_key: String,
    /// Internal secret used to sign the probe request.
    pub secret_key: String,
}

/// Aggregate outcome of one health sweep over all remote nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteNodeHealthTestStats {
    /// Nodes actually probed: the sum of `healthy` and `failed`.
    pub checked: u64,
    /// Probes that returned a valid capability snapshot with no probe error.
    pub healthy: u64,
    /// Probes that failed with a probe or compatibility error.
    pub failed: u64,
    /// Nodes not probed (disabled, not enrolled, or direct without base URL).
    pub skipped: u64,
}

struct ProbedRemoteNode {
    model: managed_follower::Model,
    probe_error: Option<AsterError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteNodeHealthTestOutcome {
    Skipped,
    Healthy,
    Failed,
}

/// Lists remote nodes offset-paginated with enrollment status attached to
/// each entry, for the admin remote-node table.
pub async fn list_paginated<S: RemoteProtocolRuntimeState>(
    state: &S,
    limit: u64,
    offset: u64,
    sort_by: AdminRemoteNodeSortBy,
    sort_order: SortOrder,
) -> Result<OffsetPage<RemoteNodeInfo>> {
    let page = load_offset_page(limit, offset, 100, |limit, offset| async move {
        let (items, total) = managed_follower_repo::find_paginated(
            state.writer_db(),
            limit,
            offset,
            sort_by,
            sort_order,
        )
        .await?;
        Ok::<_, AsterError>((items, total))
    })
    .await?;
    let node_ids: Vec<i64> = page.items.iter().map(|model| model.id).collect();
    let enrollment_statuses = enrollment_statuses_for_nodes(state, &node_ids).await?;
    let items = page
        .items
        .into_iter()
        .map(|model| {
            let enrollment_status = enrollment_statuses
                .get(&model.id)
                .copied()
                .unwrap_or(RemoteNodeEnrollmentStatus::NotStarted);
            RemoteNodeInfo::from_model(state, model, enrollment_status)
        })
        .collect();
    Ok(OffsetPage::new(items, page.total, page.limit, page.offset))
}

/// Returns one remote node with its current enrollment status and telemetry.
pub async fn get<S: RemoteProtocolRuntimeState>(state: &S, id: i64) -> Result<RemoteNodeInfo> {
    let model = managed_follower_repo::find_by_id(state.writer_db(), id).await?;
    remote_node_info(state, model).await
}

/// Registers a remote node: validates the transport configuration, stores
/// server-generated internal credentials, refreshes the driver registry,
/// and publishes a topology reload. No probe runs here; capabilities stay
/// empty until the first connection test.
pub async fn create<S: RemoteProtocolRuntimeState>(
    state: &S,
    input: CreateRemoteNodeInput,
) -> Result<RemoteNodeInfo> {
    let normalized = normalize_create_input(input)?;
    crate::services::ops::deployment::validate_remote_node_transport(
        state.config(),
        normalized.transport_mode,
        &normalized.base_url,
        normalized.is_enabled,
    )?;
    let (access_key, secret_key) = generate_managed_credentials();
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a remote node transaction",
            ))?;
    let created = managed_follower::ActiveModel {
        name: Set(normalized.name),
        base_url: Set(normalized.base_url),
        access_key: Set(access_key),
        secret_key: Set(secret_key),
        is_enabled: Set(normalized.is_enabled),
        transport_mode: Set(normalized.transport_mode),
        last_capabilities: Set("{}".to_string()),
        last_probe_error: Set(String::new()),
        last_probe_at: Set(None),
        tunnel_runtime_error: Set(String::new()),
        tunnel_last_handshake_at: Set(None),
        binding_revision: Set(1),
        binding_applied_revision: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await
    .map_err(map_remote_node_db_err)?;

    refresh_registry(state).await?;
    crate::services::ops::config::runtime::publish_storage_topology_reload_after_commit(
        state,
        "create",
        "remote_node",
        created.id,
    )
    .await;
    remote_node_info(state, created).await
}

/// Applies a partial update and bumps the binding revision when the name,
/// enabled state, or resolved transport changes. Followers on the legacy
/// push protocol additionally receive the new binding state over their
/// previous transport; newer followers pull the state themselves, so a
/// sync failure here only logs a warning and never fails the update.
pub async fn update<S: RemoteProtocolRuntimeState>(
    state: &S,
    id: i64,
    input: UpdateRemoteNodeInput,
) -> Result<RemoteNodeInfo> {
    let existing = managed_follower_repo::find_by_id(state.writer_db(), id).await?;
    let normalized = normalize_update_input(input)?;
    let next_base_url = normalized
        .base_url
        .as_deref()
        .unwrap_or(existing.base_url.as_str());
    let next_transport_mode = normalized.transport_mode.unwrap_or(existing.transport_mode);
    let next_is_enabled = normalized.is_enabled.unwrap_or(existing.is_enabled);
    let next_name = normalized.name.as_deref().unwrap_or(existing.name.as_str());
    crate::services::ops::deployment::validate_remote_node_transport(
        state.config(),
        next_transport_mode,
        next_base_url,
        next_is_enabled,
    )?;
    ensure_transport_change_keeps_referencing_policies_valid(
        state,
        id,
        next_transport_mode,
        next_base_url,
    )
    .await?;

    let previous = existing.clone();
    let binding_state_changed = next_name != existing.name
        || next_is_enabled != existing.is_enabled
        || next_transport_mode.resolve(next_base_url)
            != existing.transport_mode.resolve(&existing.base_url);
    let mut active: managed_follower::ActiveModel = existing.into();
    if let Some(value) = normalized.name {
        active.name = Set(value);
    }
    if let Some(value) = normalized.base_url {
        active.base_url = Set(value);
    }
    if let Some(value) = normalized.transport_mode {
        active.transport_mode = Set(value);
    }
    if let Some(value) = normalized.is_enabled {
        active.is_enabled = Set(value);
    }
    if binding_state_changed {
        active.binding_revision = Set(previous
            .binding_revision
            .checked_add(1)
            .ok_or_else(|| AsterError::internal_error("remote node binding_revision overflow"))?);
    }
    active.updated_at = Set(state.forge_stores().clock.now_unlocked(
        aster_forge_db::clock::WaitBound::RowLocksOf("a remote node transaction"),
    )?);

    let updated = active
        .update(state.writer_db())
        .await
        .map_err(map_remote_node_db_err)?;
    refresh_registry(state).await?;
    crate::services::ops::config::runtime::publish_storage_topology_reload_after_commit(
        state,
        "update",
        "remote_node",
        updated.id,
    )
    .await;
    // Legacy followers only understand primary-pushed binding metadata. New
    // followers reconcile desired state over their independent control plane.
    if !parse_capabilities(&updated.last_capabilities)
        .features
        .binding_state_pull
        && enrollment_status_for_node(state, updated.id).await?
            == RemoteNodeEnrollmentStatus::Completed
        && let Some(transport_node) = legacy_binding_sync_transport(&previous, &updated)
        && let Err(error) = sync_remote_binding_config_with_timeout(
            state,
            transport_node,
            &updated,
            REMOTE_BINDING_SYNC_TIMEOUT,
        )
        .await
    {
        tracing::warn!(
            remote_node_id = updated.id,
            "failed to sync remote binding config to legacy follower: {error}"
        );
    }
    remote_node_info(state, updated).await
}

fn legacy_binding_sync_transport<'a>(
    previous: &'a managed_follower::Model,
    updated: &'a managed_follower::Model,
) -> Option<&'a managed_follower::Model> {
    let effective_transport_changed = previous.transport_mode.resolve(&previous.base_url)
        != updated.transport_mode.resolve(&updated.base_url);
    if effective_transport_changed && transport_available(previous) {
        return Some(previous);
    }
    transport_available(updated).then_some(updated)
}

fn transport_available(node: &managed_follower::Model) -> bool {
    !node.transport_mode.requires_direct_base_url() || !node.base_url.trim().is_empty()
}

/// Deletes a remote node; rejected while any storage policy still
/// references it. The driver registry refresh and topology reload follow
/// the successful delete.
pub async fn delete<S: RemoteProtocolRuntimeState>(state: &S, id: i64) -> Result<()> {
    tracing::debug!(remote_node_id = id, "deleting remote node");
    let policy_refs = policy_requirements_for_node(state, id).await?.len();
    if policy_refs > 0 {
        return Err(AsterError::validation_error(format!(
            "cannot delete remote node: {policy_refs} storage policy(s) still reference it"
        )));
    }
    managed_follower_repo::delete(state.writer_db(), id).await?;
    refresh_registry(state).await?;
    crate::services::ops::config::runtime::publish_storage_topology_reload_after_commit(
        state,
        "delete",
        "remote_node",
        id,
    )
    .await;
    tracing::info!(remote_node_id = id, "deleted remote node");
    Ok(())
}

/// Runs an explicit capability probe against the enrolled remote node and
/// persists the result, including the binding-relevant policy compatibility
/// check. The returned info carries the refreshed probe state; a probe
/// error is returned as `Err` after being persisted.
pub async fn test_connection<S: RemoteProtocolRuntimeState>(
    state: &S,
    id: i64,
) -> Result<RemoteNodeInfo> {
    let node = require_completed_enrollment(state, id).await?;
    let probed = probe_and_persist_node(state, &node).await?;
    if let Some(error) = probed.probe_error {
        return Err(error);
    }
    remote_node_info(state, probed.model).await
}

/// Loads a remote node and requires its enrollment to be completed;
/// operations that talk to the follower's data or storage-target planes
/// fail with `RemoteNodeEnrollmentRequired` otherwise.
pub async fn require_completed_enrollment<S: RemoteProtocolRuntimeState>(
    state: &S,
    remote_node_id: i64,
) -> Result<managed_follower::Model> {
    let node = managed_follower_repo::find_by_id(state.writer_db(), remote_node_id).await?;
    if enrollment_status_for_node(state, node.id).await? != RemoteNodeEnrollmentStatus::Completed {
        return Err(precondition_failed_with_code(
            ApiErrorCode::RemoteNodeEnrollmentRequired,
            REMOTE_NODE_ENROLLMENT_REQUIRED_MESSAGE,
        ));
    }
    Ok(node)
}

/// Probes a remote node from caller-supplied credentials (pre-registration
/// connection test) and returns the capability snapshot without persisting
/// anything.
pub async fn test_connection_params(
    state: &impl crate::runtime::SharedRuntimeState,
    input: TestRemoteNodeInput,
) -> Result<RemoteStorageCapabilities> {
    probe_connection(&input, &state.forge_stores().clock).await
}

async fn remote_node_info<S: RemoteProtocolRuntimeState>(
    state: &S,
    model: managed_follower::Model,
) -> Result<RemoteNodeInfo> {
    let enrollment_status = enrollment_status_for_node(state, model.id).await?;
    Ok(RemoteNodeInfo::from_model(state, model, enrollment_status))
}

async fn enrollment_statuses_for_nodes<S: RemoteProtocolRuntimeState>(
    state: &S,
    node_ids: &[i64],
) -> Result<HashMap<i64, RemoteNodeEnrollmentStatus>> {
    if node_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let sessions =
        follower_enrollment_session_repo::find_by_managed_follower_ids(state.writer_db(), node_ids)
            .await?;
    let mut completed_node_ids = HashSet::new();
    let mut latest_by_node = HashMap::new();
    for session in sessions {
        if session.acked_at.is_some() {
            completed_node_ids.insert(session.managed_follower_id);
        }
        latest_by_node
            .entry(session.managed_follower_id)
            .or_insert(session);
    }

    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a remote node transaction",
            ))?;
    Ok(node_ids
        .iter()
        .copied()
        .map(|node_id| {
            let status = if completed_node_ids.contains(&node_id) {
                RemoteNodeEnrollmentStatus::Completed
            } else {
                enrollment_status_from_latest(latest_by_node.get(&node_id), now)
            };
            (node_id, status)
        })
        .collect())
}

async fn enrollment_status_for_node<S: RemoteProtocolRuntimeState>(
    state: &S,
    node_id: i64,
) -> Result<RemoteNodeEnrollmentStatus> {
    if follower_enrollment_session_repo::has_completed_for_managed_follower(
        state.writer_db(),
        node_id,
    )
    .await?
    {
        return Ok(RemoteNodeEnrollmentStatus::Completed);
    }

    let latest = follower_enrollment_session_repo::find_latest_for_managed_follower(
        state.writer_db(),
        node_id,
    )
    .await?;
    Ok(enrollment_status_from_latest(
        latest.as_ref(),
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a remote node transaction",
            ))?,
    ))
}

fn enrollment_status_from_latest(
    latest: Option<&follower_enrollment_session::Model>,
    now: chrono::DateTime<Utc>,
) -> RemoteNodeEnrollmentStatus {
    let Some(latest) = latest else {
        return RemoteNodeEnrollmentStatus::NotStarted;
    };

    if latest.acked_at.is_some() {
        return RemoteNodeEnrollmentStatus::Completed;
    }

    if latest.invalidated_at.is_some() {
        return RemoteNodeEnrollmentStatus::NotStarted;
    }

    if latest.expires_at <= now {
        return RemoteNodeEnrollmentStatus::Expired;
    }

    if latest.redeemed_at.is_some() {
        return RemoteNodeEnrollmentStatus::Redeemed;
    }

    RemoteNodeEnrollmentStatus::Pending
}

/// Periodic health sweep: probes every eligible remote node with bounded
/// concurrency, pushing binding config to legacy followers first. Disabled,
/// un-enrolled, or direct-mode nodes without a base URL are skipped.
pub async fn run_health_tests<S: RemoteProtocolRuntimeState>(
    state: &S,
) -> Result<RemoteNodeHealthTestStats> {
    let nodes = managed_follower_repo::find_all(state.writer_db()).await?;
    let node_ids = nodes.iter().map(|node| node.id).collect::<Vec<_>>();
    let enrollment_statuses = enrollment_statuses_for_nodes(state, &node_ids).await?;
    let outcomes = stream::iter(nodes.into_iter().map(|node| {
        let enrollment_status = enrollment_statuses
            .get(&node.id)
            .copied()
            .unwrap_or(RemoteNodeEnrollmentStatus::NotStarted);
        async move { run_health_test_for_node(state, node, enrollment_status).await }
    }))
    .buffer_unordered(REMOTE_NODE_HEALTH_TEST_CONCURRENCY)
    .collect::<Vec<_>>()
    .await;

    let mut stats = RemoteNodeHealthTestStats::default();
    for outcome in outcomes {
        match outcome? {
            RemoteNodeHealthTestOutcome::Skipped => stats.skipped += 1,
            RemoteNodeHealthTestOutcome::Healthy => {
                stats.checked += 1;
                stats.healthy += 1;
            }
            RemoteNodeHealthTestOutcome::Failed => {
                stats.checked += 1;
                stats.failed += 1;
            }
        }
    }

    Ok(stats)
}

/// Parses a stored capability snapshot JSON; blank or invalid values
/// degrade to conservative defaults instead of failing.
pub fn parse_capabilities(raw: &str) -> RemoteStorageCapabilities {
    RemoteStorageCapabilities::from_stored_json(raw)
}

/// Serializes a capability snapshot for persistence; a serialization
/// failure stores `{}` rather than propagating an error.
pub fn serialize_capabilities(capabilities: &RemoteStorageCapabilities) -> String {
    serde_json::to_string(capabilities).unwrap_or_else(|_| "{}".to_string())
}

async fn probe_connection(
    input: &TestRemoteNodeInput,
    clock: &aster_forge_db::clock::Clock,
) -> Result<RemoteStorageCapabilities> {
    let client = RemoteStorageClient::new(
        &input.base_url,
        &input.access_key,
        &input.secret_key,
        clock.clone(),
    )?;
    client.probe_capabilities().await
}

pub(crate) fn remote_storage_client_for_node<S: RemoteProtocolRuntimeState>(
    state: &S,
    node: &managed_follower::Model,
) -> Result<crate::storage::remote_protocol::RemoteStorageClient> {
    state.remote_protocol().client_for_node(node)
}

/// Follower control-plane pull endpoint: returns the node's binding desired
/// state and, for monotonic revisions the follower has not yet acknowledged,
/// records the acknowledged revision before responding.
pub async fn binding_desired_state<S: RemoteProtocolRuntimeState>(
    state: &S,
    remote_node: &managed_follower::Model,
    applied_revision: i64,
) -> Result<RemoteBindingDesiredState> {
    if applied_revision < 0 {
        return Err(AsterError::validation_error(
            "applied binding revision cannot be negative",
        ));
    }
    if applied_revision <= remote_node.binding_revision
        && applied_revision > remote_node.binding_applied_revision
    {
        managed_follower_repo::acknowledge_binding_revision(
            state.writer_db(),
            remote_node.id,
            applied_revision,
        )
        .await?;
    }
    Ok(RemoteBindingDesiredState {
        name: remote_node.name.clone(),
        is_enabled: remote_node.is_enabled,
        resolved_transport: remote_node.transport_mode.resolve(&remote_node.base_url),
        desired_revision: remote_node.binding_revision,
    })
}

async fn policy_requirements_for_node<S: RemoteProtocolRuntimeState>(
    state: &S,
    remote_node_id: i64,
) -> Result<Vec<(i64, RemoteDownloadStrategy, RemoteUploadStrategy)>> {
    let policies = policy_repo::find_all(state.writer_db()).await?;
    let mut requirements = Vec::new();
    for policy in policies {
        let Some(binding) = crate::storage::connectors::resolve_remote_policy_binding(
            state.driver_registry().connectors(),
            &policy,
        )?
        else {
            continue;
        };
        if binding.remote_node_id == Some(remote_node_id) {
            requirements.push((
                policy.id,
                binding.download_strategy,
                binding.upload_strategy,
            ));
        }
    }
    Ok(requirements)
}

async fn ensure_transport_change_keeps_referencing_policies_valid<S: RemoteProtocolRuntimeState>(
    state: &S,
    remote_node_id: i64,
    transport_mode: RemoteNodeTransportMode,
    base_url: &str,
) -> Result<()> {
    if !transport_mode.resolves_to_reverse_tunnel(base_url) {
        return Ok(());
    }

    for (policy_id, download_strategy, upload_strategy) in
        policy_requirements_for_node(state, remote_node_id).await?
    {
        if RemoteCapabilityResolver::requires_direct_transport_for_presigned(
            download_strategy,
            upload_strategy,
        ) {
            return Err(AsterError::validation_error(format!(
                "cannot switch remote node #{remote_node_id} to reverse tunnel while storage policy #{policy_id} uses presigned browser transfer strategies",
            )));
        }
    }
    Ok(())
}

async fn probe_and_persist_node<S: RemoteProtocolRuntimeState>(
    state: &S,
    node: &managed_follower::Model,
) -> Result<ProbedRemoteNode> {
    let capabilities = remote_storage_client_for_node(state, node)?
        .probe_capabilities()
        .await;

    let (last_capabilities, last_probe_error, probe_error) = match capabilities {
        Ok(capabilities) => {
            let policy_requirements = policy_requirements_for_node(state, node.id).await?;
            let resolver = RemoteCapabilityResolver::from_capabilities(node.id, capabilities);
            match resolver
                .ensure_binding_policy_configs_supported(&node.name, policy_requirements.as_slice())
            {
                Ok(()) => (
                    serialize_capabilities(resolver.capabilities()),
                    String::new(),
                    None,
                ),
                Err(error) => {
                    tracing::warn!(
                        remote_node_id = node.id,
                        remote_node_name = %node.name,
                        protocol_version = %resolver.capabilities().protocol_version,
                        min_supported_protocol_version = %resolver.capabilities().min_supported_protocol_version,
                        "remote storage protocol compatibility check failed during probe: {error}"
                    );
                    (
                        serialize_capabilities(resolver.capabilities()),
                        error.message().to_string(),
                        Some(error),
                    )
                }
            }
        }
        Err(error) => (
            node.last_capabilities.clone(),
            error.message().to_string(),
            Some(error),
        ),
    };
    let capabilities_changed =
        remote_capabilities_changed(&node.last_capabilities, &last_capabilities);
    let model = managed_follower_repo::touch_probe_result(
        state.writer_db(),
        node.id,
        last_capabilities,
        last_probe_error,
        Some(state.forge_stores().clock.now_unlocked(
            aster_forge_db::clock::WaitBound::RowLocksOf("a remote node transaction"),
        )?),
    )
    .await?;
    state
        .driver_registry()
        .reload_managed_followers(state.writer_db())
        .await?;
    state.driver_registry().invalidate_all();
    if capabilities_changed {
        crate::services::ops::config::runtime::publish_storage_topology_reload_after_commit(
            state,
            "update_capabilities",
            "remote_node",
            node.id,
        )
        .await;
    }

    Ok(ProbedRemoteNode { model, probe_error })
}

fn remote_capabilities_changed(previous: &str, current: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(previous),
        serde_json::from_str::<serde_json::Value>(current),
    ) {
        (Ok(previous), Ok(current)) => previous != current,
        _ => previous.trim() != current.trim(),
    }
}

async fn run_health_test_for_node<S: RemoteProtocolRuntimeState>(
    state: &S,
    node: managed_follower::Model,
    enrollment_status: RemoteNodeEnrollmentStatus,
) -> Result<RemoteNodeHealthTestOutcome> {
    if !node.is_enabled {
        return Ok(RemoteNodeHealthTestOutcome::Skipped);
    }

    if enrollment_status != RemoteNodeEnrollmentStatus::Completed {
        return Ok(RemoteNodeHealthTestOutcome::Skipped);
    }

    if node.transport_mode == RemoteNodeTransportMode::Direct && node.base_url.trim().is_empty() {
        return Ok(RemoteNodeHealthTestOutcome::Skipped);
    }

    if let Err(error) =
        sync_remote_binding_config_with_timeout(state, &node, &node, REMOTE_BINDING_SYNC_TIMEOUT)
            .await
    {
        tracing::warn!(
            remote_node_id = node.id,
            "failed to sync remote binding config during health test: {error}"
        );
    }

    let probed = probe_and_persist_node(state, &node).await?;
    Ok(if probed.probe_error.is_none() {
        RemoteNodeHealthTestOutcome::Healthy
    } else {
        RemoteNodeHealthTestOutcome::Failed
    })
}

fn normalize_create_input(input: CreateRemoteNodeInput) -> Result<CreateRemoteNodeInput> {
    Ok(CreateRemoteNodeInput {
        name: normalize_non_blank("name", &input.name)?,
        base_url: normalize_remote_base_url(&input.base_url)?,
        transport_mode: input.transport_mode,
        is_enabled: input.is_enabled,
    })
}

fn generate_managed_credentials() -> (String, String) {
    (
        format!("rn_{}", aster_forge_utils::id::new_short_token()),
        format!(
            "rns_{}{}",
            aster_forge_utils::id::new_short_token(),
            aster_forge_utils::id::new_short_token()
        ),
    )
}

fn normalize_update_input(input: UpdateRemoteNodeInput) -> Result<UpdateRemoteNodeInput> {
    Ok(UpdateRemoteNodeInput {
        name: input
            .name
            .as_deref()
            .map(|value| normalize_non_blank("name", value))
            .transpose()?,
        base_url: input
            .base_url
            .as_deref()
            .map(normalize_remote_base_url)
            .transpose()?,
        transport_mode: input.transport_mode,
        is_enabled: input.is_enabled,
    })
}

fn normalize_non_blank(field: &str, value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AsterError::validation_error(format!(
            "{field} cannot be blank"
        )));
    }
    Ok(trimmed.to_string())
}

async fn refresh_registry<S: RemoteProtocolRuntimeState>(state: &S) -> Result<()> {
    state
        .driver_registry()
        .reload_policy_snapshot(state.policy_snapshot(), state.writer_db())
        .await?;
    state
        .driver_registry()
        .reload_managed_followers(state.writer_db())
        .await?;
    state.driver_registry().invalidate_all();
    Ok(())
}

async fn sync_remote_binding_config<S: RemoteProtocolRuntimeState>(
    state: &S,
    transport_node: &managed_follower::Model,
    desired_node: &managed_follower::Model,
) -> Result<()> {
    if !transport_available(transport_node) {
        return Ok(());
    }

    let client = remote_storage_client_for_node(state, transport_node)?;
    client
        .sync_binding(&RemoteBindingSyncRequest {
            name: desired_node.name.clone(),
            is_enabled: desired_node.is_enabled,
            resolved_transport: desired_node.transport_mode.resolve(&desired_node.base_url),
            desired_revision: desired_node.binding_revision,
        })
        .await
}

async fn sync_remote_binding_config_with_timeout<S: RemoteProtocolRuntimeState>(
    state: &S,
    transport_node: &managed_follower::Model,
    desired_node: &managed_follower::Model,
    timeout: Duration,
) -> Result<()> {
    tokio::time::timeout(
        timeout,
        sync_remote_binding_config(state, transport_node, desired_node),
    )
    .await
    .map_err(|_| {
        crate::errors::storage_driver_error(
            StorageErrorKind::Transient,
            format!(
                "sync remote binding config timed out after {}s",
                timeout.as_secs()
            ),
        )
    })?
}

fn map_remote_node_db_err(error: DbErr) -> AsterError {
    if aster_forge_db::database_error_kind(&error)
        == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
    {
        validation_error_with_code(
            ApiErrorCode::RemoteNodeUniqueConflict,
            "remote node unique field conflict",
        )
    } else {
        AsterError::from(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CreateRemoteNodeInput, UpdateRemoteNodeInput, create, delete, generate_managed_credentials,
        legacy_binding_sync_transport, normalize_create_input, normalize_update_input,
        remote_capabilities_changed, update,
    };
    use crate::config::{Config, RuntimeConfig};
    use crate::db;
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use aster_drive_model::types::RemoteNodeTransportMode;
    use aster_forge_cache::CacheConfig;
    use aster_forge_db::DatabaseConfig;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailingConfigNotifier {
        publish_attempts: AtomicUsize,
    }

    #[async_trait]
    impl aster_forge_config::ConfigChangeNotifier for FailingConfigNotifier {
        async fn publish_reload(
            &self,
            _message: aster_forge_config::ConfigReloadMessage,
        ) -> aster_forge_config::Result<()> {
            self.publish_attempts.fetch_add(1, Ordering::SeqCst);
            Err(aster_forge_config::ConfigCoreError::Notification(
                aster_forge_config::ConfigNotificationError::Channel(
                    tokio::sync::broadcast::error::RecvError::Closed,
                ),
            ))
        }

        async fn subscribe(
            &self,
        ) -> aster_forge_config::Result<aster_forge_config::ConfigNotification> {
            Err(aster_forge_config::ConfigCoreError::Notification(
                aster_forge_config::ConfigNotificationError::Channel(
                    tokio::sync::broadcast::error::RecvError::Closed,
                ),
            ))
        }
    }

    async fn setup_state(
        config_sync: aster_forge_config::ConfigSyncRuntime,
    ) -> crate::runtime::PrimaryAppState {
        let database = db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("remote node service test database should connect")
        .writer()
        .clone();
        let forge_stores = crate::db::connection::migrate(
            &database,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock),
        )
        .await
        .expect("remote node service migrations should succeed");
        let runtime_config = Arc::new(RuntimeConfig::new());
        let cache = aster_forge_cache::create_cache(
            &CacheConfig {
                backend: "memory".to_string(),
                ..Default::default()
            },
            aster_forge_cache::CacheBackendFailurePolicy::ReturnError,
            aster_forge_cache::CacheMetrics::disabled(),
        )
        .await
        .expect("the test cache should build");
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        crate::runtime::PrimaryAppState {
            audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
            db_handles: aster_forge_db::DbHandles::single(database),
            forge_stores: forge_stores.clone(),
            rate_limiter: crate::runtime::test_support::memory_rate_limiter().await,
            driver_registry: Arc::new(
                DriverRegistry::noop(crate::storage::test_clock())
                    .expect("built-in storage connector registry"),
            ),
            runtime_config: runtime_config.clone(),
            policy_snapshot: Arc::new(PolicySnapshot::new()),
            config: Arc::new(Config::default()),
            cache,
            config_sync,
            metrics: aster_drive_metrics::NoopMetrics::arc(),
            mail_sender: crate::services::mail::sender::runtime_sender(runtime_config),
            storage_change_bus,
            storage_event_streams: Default::default(),
            background_task_dispatch_wakeup: aster_forge_tasks::TaskWakeup::default(),
            remote_protocol: crate::runtime::PrimaryAppState::new_remote_protocol(
                forge_stores.clock.clone(),
            ),
        }
    }

    #[test]
    fn normalize_create_input_ignores_managed_credentials() {
        let normalized = normalize_create_input(CreateRemoteNodeInput {
            name: " Edge ".to_string(),
            base_url: " https://remote.example.com/ ".to_string(),
            transport_mode: RemoteNodeTransportMode::Direct,
            is_enabled: true,
        })
        .unwrap();

        assert_eq!(normalized.name, "Edge");
        assert_eq!(normalized.base_url, "https://remote.example.com");
        assert!(normalized.is_enabled);
    }

    #[test]
    fn generate_managed_credentials_returns_prefixed_values() {
        let (access_key, secret_key) = generate_managed_credentials();

        assert!(access_key.starts_with("rn_"));
        assert!(secret_key.starts_with("rns_"));
        assert!(access_key.len() > 3);
        assert!(secret_key.len() > 4);
    }

    #[test]
    fn normalize_update_input_preserves_non_credential_fields() {
        let normalized = normalize_update_input(UpdateRemoteNodeInput {
            name: Some(" Edge ".to_string()),
            base_url: Some(" https://remote.example.com/ ".to_string()),
            transport_mode: None,
            is_enabled: Some(true),
        })
        .unwrap();

        assert_eq!(normalized.name.as_deref(), Some("Edge"));
        assert_eq!(
            normalized.base_url.as_deref(),
            Some("https://remote.example.com")
        );
        assert_eq!(normalized.is_enabled, Some(true));
    }

    #[test]
    fn remote_capabilities_change_uses_json_semantics() {
        assert!(!remote_capabilities_changed(
            r#"{"supports_list":true,"protocol_version":"v5"}"#,
            r#"{ "protocol_version": "v5", "supports_list": true }"#,
        ));
        assert!(remote_capabilities_changed(
            r#"{"protocol_version":"v5","supports_list":true}"#,
            r#"{"protocol_version":"v5","supports_list":false}"#,
        ));
        assert!(remote_capabilities_changed(
            "{}",
            r#"{"protocol_version":"v5"}"#,
        ));
    }

    #[test]
    fn remote_capabilities_change_handles_invalid_stored_values_conservatively() {
        assert!(!remote_capabilities_changed(" invalid ", "invalid"));
        assert!(remote_capabilities_changed("invalid-a", "invalid-b"));
        assert!(remote_capabilities_changed("invalid", "{}"));
    }

    #[tokio::test]
    async fn remote_node_crud_returns_committed_results_when_reload_notification_fails() {
        let notifier = Arc::new(FailingConfigNotifier {
            publish_attempts: AtomicUsize::new(0),
        });
        let shared_notifier: aster_forge_config::SharedConfigChangeNotifier = notifier.clone();
        let state = setup_state(
            aster_forge_config::ConfigSyncRuntime::with_notifier_for_test(
                crate::config::PRODUCT_NAMESPACE,
                "remote-node-notification-failure",
                shared_notifier,
            ),
        )
        .await;

        let created = create(
            &state,
            CreateRemoteNodeInput {
                name: "Committed remote".to_string(),
                base_url: "https://remote.example.com".to_string(),
                transport_mode: RemoteNodeTransportMode::Direct,
                is_enabled: true,
            },
        )
        .await
        .expect("notification failure must not change a committed create result");
        assert_eq!(created.name, "Committed remote");
        assert_eq!(notifier.publish_attempts.load(Ordering::SeqCst), 3);

        notifier.publish_attempts.store(0, Ordering::SeqCst);
        let updated = update(
            &state,
            created.id,
            UpdateRemoteNodeInput {
                name: Some("Updated remote".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("notification failure must not change a committed update result");
        assert_eq!(updated.name, "Updated remote");
        assert_eq!(notifier.publish_attempts.load(Ordering::SeqCst), 3);

        notifier.publish_attempts.store(0, Ordering::SeqCst);
        delete(&state, created.id)
            .await
            .expect("notification failure must not change a committed delete result");
        assert_eq!(notifier.publish_attempts.load(Ordering::SeqCst), 3);
        assert!(
            crate::db::repository::managed_follower_repo::find_by_id(state.writer_db(), created.id)
                .await
                .is_err(),
            "deleted remote node must stay deleted"
        );
    }

    #[tokio::test]
    async fn legacy_transport_falls_back_to_new_reverse_path_when_old_direct_path_is_unavailable() {
        let state = setup_state(aster_forge_config::ConfigSyncRuntime::disabled_for_test(
            crate::config::PRODUCT_NAMESPACE,
        ))
        .await;
        let created = create(
            &state,
            CreateRemoteNodeInput {
                name: "Legacy transition".to_string(),
                base_url: String::new(),
                transport_mode: RemoteNodeTransportMode::Direct,
                is_enabled: true,
            },
        )
        .await
        .expect("direct node without a base URL should be created");
        let previous =
            crate::db::repository::managed_follower_repo::find_by_id(state.writer_db(), created.id)
                .await
                .expect("created node should be queryable");
        let mut updated = previous.clone();
        updated.transport_mode = RemoteNodeTransportMode::ReverseTunnel;

        let selected = legacy_binding_sync_transport(&previous, &updated)
            .expect("updated reverse transport should remain available for legacy binding sync");

        assert_eq!(
            selected.transport_mode,
            RemoteNodeTransportMode::ReverseTunnel
        );
        assert!(selected.base_url.is_empty());
    }
}
