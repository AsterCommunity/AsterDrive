//! 存储策略服务子模块：`policies`。

use crate::api::api_error_code::ApiErrorCode;
use crate::api::pagination::AdminPolicySortBy;
use crate::db::repository::{file_repo, policy_repo, system_initialization_repo};
use crate::errors::{AsterError, MapAsterErr, Result, validation_error_with_code};
use crate::runtime::{
    RemoteProtocolRuntimeState, SharedRuntimeState, StorageConnectorRuntimeState, TaskRuntimeState,
};
use crate::services::commit_effects::{CommitEffects, StorageTopologyReload};
use aster_drive_model::entities::storage_policy;
use aster_drive_storage::{ConnectorConfigEnvelope, StoragePolicyConfigEnvelope};
use aster_forge_api::load_offset_page;
use aster_forge_api::{OffsetPage, SortOrder};
use aster_forge_db::transaction;
use sea_orm::{ActiveModelTrait, Set};

use super::models::{
    CreateStoragePolicyInput, StoragePolicy, StoragePolicyActionResult, StoragePolicyCapacityInfo,
    StoragePolicyDiagnostic, UpdateStoragePolicyInput,
};
use super::shared::{
    lock_default_group_assignment, serialize_allowed_types, set_default_policy_and_group,
};
use crate::storage::{
    ExecuteDraftStorageConnectorActionInput, ExecuteSavedStorageConnectorActionInput,
    StoragePolicyConnectionInput, TestDraftStorageConnectorConnectionInput,
};

/// Verifies that a remote policy binding points at a live, applied target.
///
/// Requires an explicit `remote_node_id` and `remote_storage_target_key`, that
/// the target exists on the remote node, reports no last error, and has its
/// desired revision fully applied.
async fn validate_remote_policy_target(
    client: &crate::storage::remote_protocol::RemoteStorageClient,
    binding: &crate::storage::connectors::RemotePolicyBindingProjection,
) -> Result<()> {
    let remote_node_id = binding.remote_node_id.ok_or_else(|| {
        validation_error_with_code(
            ApiErrorCode::PolicyRemoteNodeRequired,
            "remote storage policy requires remote_node_id",
        )
    })?;
    let target_key = binding
        .remote_storage_target_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::PolicyRemoteStorageTargetRequired,
                "remote storage policy requires remote_storage_target_key",
            )
        })?;
    let target = client
        .list_storage_targets()
        .await?
        .into_iter()
        .find(|target| target.target_key == target_key)
        .ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::RemoteStorageTargetNotFound,
                format!(
                    "remote storage target '{target_key}' is not configured on remote node #{remote_node_id}"
                ),
            )
        })?;
    if !target.last_error.trim().is_empty() {
        return Err(validation_error_with_code(
            ApiErrorCode::RemoteStorageTargetUnavailable,
            format!(
                "remote storage target '{}' is not ready: {}",
                target.target_key, target.last_error
            ),
        ));
    }
    if target.applied_revision < target.desired_revision {
        return Err(validation_error_with_code(
            ApiErrorCode::RemoteStorageTargetNotApplied,
            format!(
                "remote storage target '{}' is pending apply",
                target.target_key
            ),
        ));
    }
    Ok(())
}

/// Enforces location immutability for remote storage policies.
///
/// Compares the existing and candidate remote bindings: node id and base path
/// must never change, and the target key may only be set when it was absent
/// before. Returns whether the update only newly binds a legacy target key.
fn ensure_remote_policy_location_unchanged(
    connectors: &crate::storage::connectors::StorageConnectorRegistry,
    existing: &storage_policy::Model,
    candidate: &ConnectorConfigEnvelope,
) -> Result<bool> {
    let Some(existing_binding) =
        crate::storage::connectors::resolve_remote_policy_binding(connectors, existing)?
    else {
        return Ok(false);
    };
    let candidate_binding =
        crate::storage::connectors::resolve_remote_policy_binding_from_config(candidate)?
            .ok_or_else(|| {
                AsterError::internal_error(
                    "remote storage policy candidate has no remote binding projection",
                )
            })?;
    if existing_binding.remote_node_id != candidate_binding.remote_node_id
        || existing_binding.base_path != candidate_binding.base_path
    {
        return Err(validation_error_with_code(
            ApiErrorCode::PolicyRemoteStorageLocationImmutable,
            "remote storage policy location cannot be changed; create a new policy and migrate existing data",
        ));
    }
    match (
        existing_binding.remote_storage_target_key.as_deref(),
        candidate_binding.remote_storage_target_key.as_deref(),
    ) {
        (current, candidate) if current == candidate => Ok(false),
        (None, Some(_)) => Ok(true),
        _ => Err(validation_error_with_code(
            ApiErrorCode::PolicyRemoteStorageLocationImmutable,
            "remote storage policy location cannot be changed; create a new policy and migrate existing data",
        )),
    }
}

/// Lists storage policies with offset pagination, sorting and keyword filtering.
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    limit: u64,
    offset: u64,
    sort_by: AdminPolicySortBy,
    sort_order: SortOrder,
    keyword: Option<&str>,
) -> Result<OffsetPage<StoragePolicy>> {
    load_offset_page(limit, offset, 100, |limit, offset| async move {
        let (items, total) = policy_repo::find_paginated(
            state.reader_db(),
            limit,
            offset,
            sort_by,
            sort_order,
            keyword,
        )
        .await?;
        let items = items
            .into_iter()
            .map(StoragePolicy::try_from)
            .collect::<Result<Vec<_>>>()?;
        Ok((items, total))
    })
    .await
}

/// Loads one storage policy by id, decoded from its persisted config envelope.
pub async fn get(state: &impl SharedRuntimeState, id: i64) -> Result<StoragePolicy> {
    policy_repo::find_by_id(state.reader_db(), id)
        .await
        .and_then(StoragePolicy::try_from)
}

/// Reports local blob usage for a policy together with a live capacity probe.
pub async fn capacity_info(
    state: &impl SharedRuntimeState,
    id: i64,
) -> Result<StoragePolicyCapacityInfo> {
    let policy = policy_repo::find_by_id(state.reader_db(), id).await?;
    let driver = state.driver_registry().get_driver(&policy)?;
    let blob_summary = file_repo::summarize_blobs_by_policy(state.reader_db(), policy.id).await?;
    let observed_at = state
        .forge_stores()
        .clock
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    let (capacity, diagnostic) =
        capacity_info_or_status(driver.as_ref(), &policy.connector_id, observed_at).await;
    Ok(StoragePolicyCapacityInfo {
        policy_id: policy.id,
        connector_id: policy.connector_id,
        blob_count: blob_summary.count,
        blob_total_bytes: blob_summary.total_size,
        capacity,
        diagnostic,
    })
}

/// Probes driver capacity and maps failure kinds into the reporting status.
///
/// Unsupported drivers yield an explicit unsupported status; other failures
/// are logged and returned as an unavailable status with a sanitized
/// diagnostic, both observed at `observed_at`. Capacity never fails the caller's request.
pub(crate) async fn capacity_info_or_status(
    driver: &dyn aster_drive_storage::StorageDriver,
    connector_id: &str,
    observed_at: chrono::DateTime<chrono::Utc>,
) -> (
    aster_drive_storage::StorageCapacityInfo,
    Option<StoragePolicyDiagnostic>,
) {
    match driver.capacity_info().await {
        Ok(capacity) => (capacity, None),
        Err(error) if error.kind() == aster_drive_storage::StorageErrorKind::Unsupported => {
            let error = AsterError::from(error);
            (
                aster_drive_storage::StorageCapacityInfo::unsupported(
                    format!("{}_driver", connector_id),
                    observed_at,
                ),
                StoragePolicyDiagnostic::from_error(&error),
            )
        }
        Err(error) => {
            let error = AsterError::from(error);
            let kind = error
                .storage_error_kind()
                .map(|kind| kind.as_str())
                .unwrap_or("unknown");
            let api_code = error.api_error_code().as_str();
            tracing::warn!(
                connector_id,
                kind,
                api_code,
                "storage capacity observability failed"
            );
            (
                aster_drive_storage::StorageCapacityInfo::unavailable(
                    format!("{}_driver", connector_id),
                    observed_at,
                ),
                StoragePolicyDiagnostic::from_error(&error),
            )
        }
    }
}

/// Creates a storage policy from a validated connection payload.
///
/// Normalizes and validates connector config and behavior, blocks connectors
/// that cannot run in the current deployment or setup state, and persists the
/// policy, its credential and the default-group transfer in one transaction.
/// Remote bindings additionally verify enrollment and target readiness inside
/// that transaction. After commit the credential registry, policy snapshot and
/// public support caches are refreshed and a topology reload is published.
pub async fn create(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    input: CreateStoragePolicyInput,
) -> Result<StoragePolicy> {
    let CreateStoragePolicyInput {
        name,
        connection,
        max_file_size,
        chunk_size,
        is_default,
        allowed_types,
    } = input;
    let connectors = state.driver_registry().connectors();
    let connection =
        crate::storage::connectors::normalize_connection(connectors, state.writer_db(), connection)
            .await?;
    let StoragePolicyConnectionInput {
        behavior,
        storage:
            crate::storage::StorageConnectionInput {
                connector_config,
                credential,
            },
    } = connection;
    let behavior = behavior.normalized();
    let connector_id = connector_config.connector_id.as_str().to_string();
    crate::services::ops::deployment::validate_storage_policy_driver(
        connectors,
        state.config(),
        &connector_config.connector_id,
    )?;
    let connector = connectors.require_input_connector(&connector_config.connector_id)?;
    connector.validate_policy_behavior(&behavior)?;
    let descriptor = connector.descriptor();
    let setup_state_at_admission =
        crate::services::storage_policy::connector_catalog::validate_connector_for_current_setup_state(
            state.writer_db(),
            &descriptor,
        )
        .await?;
    let allowed_types = allowed_types.unwrap_or_default();
    let persisted_connector_config = ConnectorConfigEnvelope::new(
        connector_config.connector_id.clone(),
        connector_config.schema_version,
        serde_json::to_value(&connector_config.values).map_err(|error| {
            AsterError::internal_error(format!("serialize connector config: {error}"))
        })?,
    );
    let storage_config =
        aster_drive_storage::encode_storage_policy_config(persisted_connector_config, behavior)
            .map(aster_drive_model::types::StoredStoragePolicyConfig)
            .map_err(|error| {
                AsterError::internal_error(format!("serialize storage policy config: {error}"))
            })?;
    let max_file_size =
        aster_drive_storage::field_contract::normalize_storage_policy_max_file_size(max_file_size)?;
    let chunk_size = chunk_size.unwrap_or(5_242_880);
    let creates_initial_default_policy = is_default
        && setup_state_at_admission
            == crate::services::system_setup::SystemSetupState::NeedsStorage;

    let remote_binding =
        crate::storage::connectors::resolve_remote_policy_binding_from_config(&connector_config)?;
    let remote_client = if let Some(binding) = remote_binding.as_ref() {
        let remote_node_id = binding.remote_node_id.ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::PolicyRemoteNodeRequired,
                "remote storage policy requires remote_node_id",
            )
        })?;
        let node = crate::services::remote::remote_node::require_completed_enrollment(
            state,
            remote_node_id,
        )
        .await?;
        Some(crate::services::remote::remote_node::remote_storage_client_for_node(state, &node)?)
    } else {
        None
    };

    let result = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let topology = match (remote_binding.as_ref(), remote_client.as_ref()) {
                (Some(remote_binding), Some(remote_client)) => {
                    let topology =
                        lock_default_group_assignment(&state.forge_stores().system_config, txn)
                            .await?;
                    validate_remote_policy_target(remote_client, remote_binding).await?;
                    Some(topology)
                }
                _ => None,
            };
            let setup = match creates_initial_default_policy {
                true => {
                    let setup = system_initialization_repo::acquire_setup_lock(
                        &state.forge_stores().system_config,
                        txn,
                    )
                    .await?;
                    crate::services::system_setup::require_needs_storage(txn).await?;
                    Some(setup)
                }
                false => None,
            };
            // Under the configuration row lock when this path took it.
            let clock = &state.forge_stores().clock;
            let now = match setup.as_ref().or(topology.as_ref()) {
                Some(lock) => clock.now(lock)?,
                None => clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a storage topology transaction",
                ))?,
            };
            let model = storage_policy::ActiveModel {
                name: Set(name),
                max_file_size: Set(max_file_size),
                allowed_types: Set(serialize_allowed_types(&allowed_types)?),
                connector_id: Set(connector_id),
                storage_config: Set(storage_config),
                is_default: Set(false),
                chunk_size: Set(chunk_size),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            };
            let result = policy_repo::create(txn, model).await?;
            crate::storage::connectors::persist_credential(
                connectors,
                txn,
                &state.config().auth.storage_credential_secret_key,
                result.id,
                &connector_config,
                credential,
            )
            .await?;
            if is_default {
                set_default_policy_and_group(
                    &state.forge_stores().system_config,
                    txn,
                    result.id,
                    &state.forge_stores().clock,
                )
                .await?;
            }
            effects.reload_storage_topology(
                StorageTopologyReload::notify("create", "storage_policy", result.id)
                    .reload_credentials(true)
                    .reload_policy_snapshot()
                    .invalidate_public_media_caches(),
            );
            Ok::<_, AsterError>(result)
        },
    )
    .await?;
    policy_repo::find_by_id(state.writer_db(), result.id)
        .await
        .and_then(StoragePolicy::try_from)
}

/// Deletes a storage policy after proving nothing still references it.
///
/// Refuses while blobs or placement targets reference the policy; live upload
/// sessions require `force`, which cleans their temp state and schedules a
/// deferred cleanup task. The reference checks are repeated inside the write
/// transaction under the default-group assignment lock. After commit the
/// driver is invalidated before the snapshot reload, so requests never observe
/// a deleted policy row with a stale driver cache.
pub async fn delete(state: &(impl TaskRuntimeState + Sync), id: i64, force: bool) -> Result<()> {
    let policy = policy_repo::find_by_id(state.writer_db(), id).await?;
    tracing::debug!(
        policy_id = id,
        policy_name = %policy.name,
        force,
        "deleting storage policy"
    );

    let blob_count =
        crate::db::repository::file_repo::count_blobs_by_policy(state.writer_db(), id).await?;
    if blob_count > 0 {
        return Err(validation_error_with_code(
            ApiErrorCode::PolicyBlobReferencesExist,
            format!("cannot delete policy: {blob_count} blob(s) still reference it"),
        ));
    }

    let group_ref_count = crate::db::repository::policy_placement_repo::count_targets_by_policy(
        state.writer_db(),
        id,
    )
    .await?;
    if group_ref_count > 0 {
        return Err(AsterError::validation_error(format!(
            "cannot delete policy: {group_ref_count} placement target(s) still reference it"
        )));
    }

    let upload_session_count =
        crate::db::repository::upload_session_repo::count_by_policy(state.writer_db(), id).await?;
    if upload_session_count > 0 {
        if !force {
            return Err(validation_error_with_code(
                ApiErrorCode::PolicyUploadSessionsExist,
                format!(
                    "cannot delete policy: {upload_session_count} upload session(s) still reference it"
                ),
            ));
        }

        let cleanup =
            crate::services::files::upload::cleanup_before_forced_policy_delete(state, id).await?;
        let cleanup_task =
            crate::services::task::storage_policy_cleanup::create_storage_policy_temp_cleanup_task(
                state,
                &policy,
                &cleanup.deferred_temp_keys,
                &cleanup.deferred_multipart_uploads,
            )
            .await?;
        tracing::info!(
            policy_id = id,
            upload_session_count,
            cleaned = cleanup.cleaned,
            deferred_temp_keys = cleanup.deferred_temp_keys.len(),
            deferred_multipart_uploads = cleanup.deferred_multipart_uploads.len(),
            cleanup_task_id = cleanup_task.as_ref().map(|task| task.id),
            "force-cleaned upload sessions before deleting policy"
        );
    }

    let policy = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let _topology =
                lock_default_group_assignment(&state.forge_stores().system_config, txn).await?;
            let policy = policy_repo::find_by_id(txn, id).await?;

            let blob_count =
                crate::db::repository::file_repo::count_blobs_by_policy(txn, id).await?;
            if blob_count > 0 {
                return Err(validation_error_with_code(
                    ApiErrorCode::PolicyBlobReferencesExist,
                    format!("cannot delete policy: {blob_count} blob(s) still reference it"),
                ));
            }

            let group_ref_count =
                crate::db::repository::policy_placement_repo::count_targets_by_policy(txn, id)
                    .await?;
            if group_ref_count > 0 {
                return Err(AsterError::validation_error(format!(
                    "cannot delete policy: {group_ref_count} placement target(s) still reference it"
                )));
            }

            let upload_session_count =
                crate::db::repository::upload_session_repo::count_by_policy(txn, id).await?;
            if upload_session_count > 0 {
                return Err(validation_error_with_code(
                    ApiErrorCode::PolicyUploadSessionsExist,
                    format!(
                        "cannot delete policy: {upload_session_count} upload session(s) \
                         still reference it"
                    ),
                ));
            }

            let cleared =
                crate::db::repository::folder_repo::clear_policy_references(txn, id).await?;
            if cleared > 0 {
                tracing::info!(
                    "cleared policy_id on {cleared} folders before deleting policy #{id}"
                );
            }

            policy_repo::delete(txn, id).await?;
            effects.reload_storage_topology(
                StorageTopologyReload::notify("delete", "storage_policy", id)
                    .invalidate_driver(id)
                    .reload_policy_snapshot()
                    .invalidate_public_media_caches(),
            );
            Ok::<_, AsterError>(policy)
        },
    )
    .await?;
    tracing::info!(
        policy_id = id,
        policy_name = %policy.name,
        force,
        "deleted storage policy"
    );
    Ok(())
}

/// Applies a partial update to a storage policy.
///
/// The connector id cannot change; config, behavior, limits, allowed types and
/// credentials are patched in one transaction. Saved static secrets are
/// re-validated against the candidate config even for config-only updates, so
/// a delivery-mode change never persists unusable credentials. Remote policy
/// locations stay immutable. After commit the driver is invalidated before the
/// snapshot reload to avoid a window where writes hit stale endpoints or
/// credentials.
pub async fn update(
    state: &(impl RemoteProtocolRuntimeState + Sync),
    id: i64,
    input: UpdateStoragePolicyInput,
) -> Result<StoragePolicy> {
    let UpdateStoragePolicyInput {
        name,
        connector_config,
        behavior,
        credential,
        max_file_size,
        chunk_size,
        is_default,
        allowed_types,
    } = input;
    let mut credential_updated = credential.is_some();
    let existing = policy_repo::find_by_id(state.writer_db(), id).await?;
    let existing_storage_config: StoragePolicyConfigEnvelope =
        serde_json::from_str(existing.storage_config.as_ref()).map_err(|error| {
            AsterError::database_operation(format!(
                "storage policy {} has invalid storage_config: {error}",
                existing.id
            ))
        })?;
    if existing_storage_config.connector.connector_id.as_str() != existing.connector_id {
        return Err(AsterError::database_operation(format!(
            "storage policy {} connector id does not match storage_config",
            existing.id
        )));
    }
    let connectors = state.driver_registry().connectors();
    let (connector_config, binds_legacy_remote_target) = match connector_config {
        Some(connector_config) => {
            if connector_config.connector_id.as_str() != existing.connector_id {
                return Err(AsterError::validation_error(
                    "storage policy connector_id cannot be changed by patch",
                ));
            }
            let connector_config = crate::storage::connectors::normalize_connector_config(
                connectors,
                state.writer_db(),
                connector_config,
            )
            .await?;
            let binds_legacy_remote_target =
                ensure_remote_policy_location_unchanged(connectors, &existing, &connector_config)?;
            (connector_config, binds_legacy_remote_target)
        }
        None => (
            ConnectorConfigEnvelope::new(
                existing_storage_config.connector.connector_id.clone(),
                existing_storage_config.connector.schema_version,
                serde_json::from_value(existing_storage_config.connector.values.clone()).map_err(
                    |error| {
                        AsterError::database_operation(format!(
                            "storage policy {} connector config must be a JSON object: {error}",
                            existing.id
                        ))
                    },
                )?,
            ),
            false,
        ),
    };
    let behavior = behavior
        .unwrap_or(existing_storage_config.behavior.values)
        .normalized();
    connectors
        .require_input_connector(&connector_config.connector_id)?
        .validate_policy_behavior(&behavior)?;
    let persisted_connector_config = ConnectorConfigEnvelope::new(
        connector_config.connector_id.clone(),
        connector_config.schema_version,
        serde_json::to_value(&connector_config.values).map_err(|error| {
            AsterError::internal_error(format!("serialize connector config: {error}"))
        })?,
    );
    let storage_config =
        aster_drive_storage::encode_storage_policy_config(persisted_connector_config, behavior)
            .map(aster_drive_model::types::StoredStoragePolicyConfig)
            .map_err(|error| {
                AsterError::internal_error(format!("serialize storage policy config: {error}"))
            })?;

    let legacy_target_binding = if binds_legacy_remote_target {
        crate::storage::connectors::resolve_remote_policy_binding_from_config(&connector_config)?
    } else {
        None
    };
    let legacy_target_client = if let Some(binding) = legacy_target_binding.as_ref() {
        let remote_node_id = binding.remote_node_id.ok_or_else(|| {
            validation_error_with_code(
                ApiErrorCode::PolicyRemoteNodeRequired,
                "remote storage policy requires remote_node_id",
            )
        })?;
        let node = crate::services::remote::remote_node::require_completed_enrollment(
            state,
            remote_node_id,
        )
        .await?;
        Some(crate::services::remote::remote_node::remote_storage_client_for_node(state, &node)?)
    } else {
        None
    };

    let result = transaction::with_effects(
        state.writer_db(),
        CommitEffects::new(state),
        async |txn, effects| {
            let topology = match (
                legacy_target_binding.as_ref(),
                legacy_target_client.as_ref(),
            ) {
                (Some(binding), Some(client)) => {
                    let topology =
                        lock_default_group_assignment(&state.forge_stores().system_config, txn)
                            .await?;
                    validate_remote_policy_target(client, binding).await?;
                    Some(topology)
                }
                _ => None,
            };
            if let Some(false) = is_default
                && existing.is_default
                && policy_repo::find_default(txn).await?.is_some()
            {
                let all = policy_repo::find_all(txn).await?;
                let default_count = all.iter().filter(|p| p.is_default).count();
                if default_count <= 1 {
                    return Err(AsterError::validation_error(
                        "cannot unset the only default storage policy",
                    ));
                }
            }

            let existing_is_default = existing.is_default;
            // Resolve saved secrets inside the write transaction even for config-only
            // updates. A delivery-mode change must not persist unusable credentials.
            let candidate_connector =
                connectors.require_input_connector(&connector_config.connector_id)?;
            let candidate_descriptor = candidate_connector.descriptor();
            if candidate_descriptor.credential_mode
                == aster_drive_storage::StorageConnectorCredentialMode::StaticSecret
                && candidate_descriptor.fields.iter().any(|field| {
                    field.scope == aster_drive_storage::StorageConnectorFieldScope::StaticCredential
                        && !field.required_when.is_empty()
                })
            {
                let mut candidate_credential = credential.clone().unwrap_or(
                    crate::storage::StorageConnectorCredentialInput::Static(serde_json::json!({})),
                );
                if let Some(saved) =
                    crate::db::repository::storage_policy_connector_credential_repo::find_by_policy(
                        txn, id,
                    )
                    .await?
                {
                    let descriptor = candidate_connector.descriptor();
                    let saved = crate::storage::connectors::decode_connector_credential(
                        &state.config().auth.storage_credential_secret_key,
                        &saved,
                        &descriptor.connector_id,
                        descriptor.credential_schema_version.unwrap_or(1),
                    )?;
                    candidate_credential =
                        crate::storage::connectors::merge_saved_static_credential(
                            candidate_credential,
                            saved,
                        )?;
                }
                candidate_connector
                    .validate_connection_credential(&connector_config, &candidate_credential)?;
            }
            connectors
                .require_policy(&existing)?
                .validate_policy_update(txn, &existing, &connector_config)
                .await?;
            let mut active: storage_policy::ActiveModel = existing.into();
            if let Some(v) = name {
                active.name = Set(v);
            }
            if let Some(v) = max_file_size {
                active.max_file_size = Set(
                    aster_drive_storage::field_contract::normalize_storage_policy_max_file_size(v)?,
                );
            }
            if let Some(v) = chunk_size {
                active.chunk_size = Set(v);
            }
            if let Some(v) = is_default {
                active.is_default = Set(v && existing_is_default);
            }
            if let Some(v) = allowed_types {
                active.allowed_types = Set(serialize_allowed_types(&v)?);
            }
            active.storage_config = Set(storage_config);
            // Under the storage topology lock when this path took it.
            let clock = &state.forge_stores().clock;
            active.updated_at = Set(match topology.as_ref() {
                Some(topology) => clock.now(topology)?,
                None => clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a storage topology transaction",
                ))?,
            });
            let result = active
                .update(txn)
                .await
                .map_aster_err(AsterError::database_operation)?;

            if credential.is_none() {
                credential_updated = connectors
                    .require_policy(&result)?
                    .reconcile_saved_credential(
                        txn,
                        &state.config().auth.storage_credential_secret_key,
                        &result,
                    )
                    .await?;
            }
            if let Some(credential) = credential {
                crate::storage::connectors::persist_credential(
                    connectors,
                    txn,
                    &state.config().auth.storage_credential_secret_key,
                    result.id,
                    &connector_config,
                    credential,
                )
                .await?;
            }

            if is_default == Some(true) {
                set_default_policy_and_group(
                    &state.forge_stores().system_config,
                    txn,
                    result.id,
                    &state.forge_stores().clock,
                )
                .await?;
            }
            // The driver is invalidated before the snapshot reload: in the reverse order a
            // reader could pair the new policy model with the old cached driver and send
            // writes to the old endpoint, bucket or credential without any error.
            effects.reload_storage_topology(
                StorageTopologyReload::notify("update", "storage_policy", result.id)
                    .reload_credentials(credential_updated)
                    .invalidate_driver(id)
                    .reload_policy_snapshot()
                    .invalidate_public_media_caches(),
            );
            Ok::<_, AsterError>(result)
        },
    )
    .await?;
    policy_repo::find_by_id(state.writer_db(), result.id)
        .await
        .and_then(StoragePolicy::try_from)
}

/// Tests the saved connection of the system default storage policy.
pub async fn test_default_connection<S: SharedRuntimeState + Sync>(state: &S) -> Result<()> {
    let policy = state
        .policy_snapshot()
        .system_default_policy()
        .ok_or_else(|| {
            AsterError::storage_policy_not_found("system default storage policy not found")
        })?;
    crate::storage::connectors::test_saved_connection(
        state.driver_registry().connectors(),
        state,
        &policy,
    )
    .await
}

/// Tests the saved connection of an existing storage policy.
pub async fn test_connection<S: StorageConnectorRuntimeState + Sync>(
    state: &S,
    id: i64,
) -> Result<()> {
    let policy = policy_repo::find_by_id(state.writer_db(), id).await?;
    crate::storage::connectors::test_saved_connection(
        state.driver_registry().connectors(),
        state,
        &policy,
    )
    .await
}

/// Tests a draft connection with user-supplied values, before saving the policy.
pub async fn test_connection_params<S: RemoteProtocolRuntimeState + Sync>(
    state: &S,
    input: TestDraftStorageConnectorConnectionInput,
) -> Result<()> {
    crate::storage::connectors::test_draft_connection(
        state.driver_registry().connectors(),
        state,
        input,
    )
    .await
}

/// Runs a connector action against a saved policy and wraps the connector result.
pub async fn execute_saved_action<S: StorageConnectorRuntimeState + Sync>(
    state: &S,
    id: i64,
    input: ExecuteSavedStorageConnectorActionInput,
) -> Result<StoragePolicyActionResult> {
    let policy = policy_repo::find_by_id(state.writer_db(), id).await?;
    crate::storage::connectors::execute_saved_action(
        state.driver_registry().connectors(),
        state,
        &policy,
        input,
    )
    .await
    .map(Into::into)
}

/// Runs a connector action with draft connection values and wraps the result.
pub async fn execute_draft_action<S: RemoteProtocolRuntimeState + Sync>(
    state: &S,
    input: ExecuteDraftStorageConnectorActionInput,
) -> Result<StoragePolicyActionResult> {
    crate::storage::connectors::execute_draft_action(
        state.driver_registry().connectors(),
        state,
        input,
    )
    .await
    .map(Into::into)
}

#[cfg(test)]
mod tests {
    use aster_forge_utils::time::{SystemClock, TimeSource as _};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use sea_orm::ActiveValue::Set;
    use tokio::io::AsyncRead;

    use super::*;
    use crate::config::{Config, RuntimeConfig};
    use crate::db;
    use crate::storage::{DriverRegistry, PolicySnapshot};
    use aster_drive_storage::error::storage_driver_error;
    use aster_drive_storage::traits::driver::{BlobMetadata, StorageDriver};
    use aster_drive_storage::traits::extensions::{StorageCapacityInfo, StorageCapacityStatus};
    use aster_forge_cache::CacheConfig;
    use aster_forge_db::DatabaseConfig;

    async fn setup_state_with_config_sync(
        config_sync: aster_forge_config::ConfigSyncRuntime,
    ) -> crate::runtime::PrimaryAppState {
        let db = db::connection::open(
            &DatabaseConfig {
                url: "sqlite::memory:".into(),
                pool_size: 1,
                retry_count: 0,
            },
            &aster_drive_metrics::NoopMetrics::arc(),
        )
        .await
        .expect("policy service test DB should connect")
        .writer()
        .clone();
        let forge_stores =
            crate::storage::connectors::test_support::migrate_current_storage_test_schema(&db)
                .await;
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
        let mut config = Config::default();
        config.auth.storage_credential_secret_key =
            "storage-token-test-master-key-32bytes".to_string();
        let storage_change_bus = crate::services::events::storage_change::StorageChangeBus::new(
            crate::services::events::storage_change::STORAGE_CHANGE_CHANNEL_CAPACITY,
        );

        crate::runtime::PrimaryAppState {
            audit_writer: crate::runtime::test_support::audit_writer(&forge_stores).await,
            db_handles: aster_forge_db::DbHandles::single(db),
            forge_stores: forge_stores.clone(),
            rate_limiter: crate::runtime::test_support::memory_rate_limiter().await,
            driver_registry: Arc::new(
                DriverRegistry::noop(crate::storage::test_clock())
                    .expect("built-in storage connector registry"),
            ),
            runtime_config: runtime_config.clone(),
            policy_snapshot: Arc::new(PolicySnapshot::new()),
            config: Arc::new(config),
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

    async fn setup_state() -> crate::runtime::PrimaryAppState {
        setup_state_with_config_sync(aster_forge_config::ConfigSyncRuntime::disabled_for_test(
            crate::config::PRODUCT_NAMESPACE,
        ))
        .await
    }

    fn local_policy_input(name: &str) -> CreateStoragePolicyInput {
        CreateStoragePolicyInput {
            name: name.to_string(),
            connection: crate::storage::connectors::test_support::local_connection("data/uploads"),
            max_file_size: 0,
            chunk_size: Some(5_242_880),
            is_default: false,
            allowed_types: None,
        }
    }

    struct CapacityErrorDriver(aster_drive_storage::StorageError);

    #[async_trait]
    impl StorageDriver for CapacityErrorDriver {
        async fn put(&self, _path: &str, _data: &[u8]) -> aster_drive_storage::Result<String> {
            Err(self.0.clone())
        }

        async fn get(&self, _path: &str) -> aster_drive_storage::Result<Vec<u8>> {
            Err(self.0.clone())
        }

        async fn get_stream(
            &self,
            _path: &str,
        ) -> aster_drive_storage::Result<Box<dyn AsyncRead + Unpin + Send>> {
            Err(self.0.clone())
        }

        async fn delete(&self, _path: &str) -> aster_drive_storage::Result<()> {
            Err(self.0.clone())
        }

        async fn exists(&self, _path: &str) -> aster_drive_storage::Result<bool> {
            Err(self.0.clone())
        }

        async fn metadata(&self, _path: &str) -> aster_drive_storage::Result<BlobMetadata> {
            Err(self.0.clone())
        }

        async fn capacity_info(&self) -> aster_drive_storage::Result<StorageCapacityInfo> {
            Err(self.0.clone())
        }
    }

    #[tokio::test]
    async fn capacity_errors_keep_connector_identity_and_retryability() {
        let observed_at =
            aster_forge_utils::time::TimeSource::now(&aster_forge_utils::time::SystemClock);
        let unsupported = CapacityErrorDriver(storage_driver_error(
            aster_drive_storage::StorageErrorKind::Unsupported,
            "capacity is not exposed",
        ));
        let (capacity, diagnostic) =
            capacity_info_or_status(&unsupported, "asterdrive.storage.s3", observed_at).await;
        assert_eq!(capacity.status, StorageCapacityStatus::Unsupported);
        assert_eq!(capacity.source, "asterdrive.storage.s3_driver");
        assert!(!diagnostic.unwrap().retryable);

        let transient = CapacityErrorDriver(storage_driver_error(
            aster_drive_storage::StorageErrorKind::Transient,
            "capacity probe timed out",
        ));
        let (capacity, diagnostic) =
            capacity_info_or_status(&transient, "asterdrive.storage.local", observed_at).await;
        assert_eq!(capacity.status, StorageCapacityStatus::Unavailable);
        assert!(diagnostic.unwrap().retryable);
    }

    #[tokio::test]
    async fn create_and_update_reject_negative_max_file_size() {
        let state = setup_state().await;
        let mut input = local_policy_input("Local");
        input.max_file_size = -1;
        let error = create(&state, input)
            .await
            .expect_err("negative create max_file_size must fail");
        assert!(error.message().contains("must be non-negative"));

        let policy = create(&state, local_policy_input("Local")).await.unwrap();
        let error = update(
            &state,
            policy.id,
            UpdateStoragePolicyInput {
                max_file_size: Some(-1),
                ..Default::default()
            },
        )
        .await
        .expect_err("negative update max_file_size must fail");
        assert!(error.message().contains("must be non-negative"));
    }

    struct FlakyNotifier {
        attempts: AtomicUsize,
        failures_remaining: AtomicUsize,
    }

    #[async_trait]
    impl aster_forge_config::ConfigChangeNotifier for FlakyNotifier {
        async fn publish_reload(
            &self,
            _message: aster_forge_config::ConfigReloadMessage,
        ) -> aster_forge_config::Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let mut remaining = self.failures_remaining.load(Ordering::SeqCst);
            let failed = loop {
                let Some(next) = remaining.checked_sub(1) else {
                    break false;
                };
                match self.failures_remaining.compare_exchange_weak(
                    remaining,
                    next,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(current) => remaining = current,
                }
            };
            if failed {
                Err(aster_forge_config::ConfigCoreError::Notification(
                    aster_forge_config::ConfigNotificationError::Channel(
                        tokio::sync::broadcast::error::RecvError::Closed,
                    ),
                ))
            } else {
                Ok(())
            }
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

    #[tokio::test]
    async fn committed_create_survives_notification_failure_and_retries() {
        let notifier = Arc::new(FlakyNotifier {
            attempts: AtomicUsize::new(0),
            failures_remaining: AtomicUsize::new(3),
        });
        let shared_notifier: aster_forge_config::SharedConfigChangeNotifier = notifier.clone();
        let state = setup_state_with_config_sync(
            aster_forge_config::ConfigSyncRuntime::with_notifier_for_test(
                crate::config::PRODUCT_NAMESPACE,
                "policy-notification-test",
                shared_notifier,
            ),
        )
        .await;

        let policy = create(&state, local_policy_input("Committed"))
            .await
            .expect("notification failure must not undo committed policy");
        assert_eq!(policy.name, "Committed");
        assert_eq!(notifier.attempts.load(Ordering::SeqCst), 3);
        assert!(
            policy_repo::find_by_id(state.writer_db(), policy.id)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn remote_policy_descriptor_requires_explicit_target_key() {
        let state = setup_state().await;
        let now = SystemClock.now();
        let remote_node = crate::db::repository::managed_follower_repo::create(
            state.writer_db(),
            aster_drive_model::entities::managed_follower::ActiveModel {
                name: Set("Remote Node".to_string()),
                base_url: Set("http://127.0.0.1:9".to_string()),
                access_key: Set("remote-ak".to_string()),
                secret_key: Set("remote-sk".to_string()),
                is_enabled: Set(true),
                last_capabilities: Set(serde_json::to_string(
                    &crate::storage::remote_protocol::RemoteStorageCapabilities::current(),
                )
                .unwrap()),
                last_probe_error: Set(String::new()),
                last_probe_at: Set(Some(now)),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let error = create(
            &state,
            CreateStoragePolicyInput {
                name: "Remote".to_string(),
                connection: crate::storage::connectors::test_support::remote_connection(
                    "",
                    Some(remote_node.id),
                    None,
                ),
                max_file_size: 0,
                chunk_size: Some(5_242_880),
                is_default: false,
                allowed_types: None,
            },
        )
        .await
        .expect_err("remote target key must be explicit");
        assert_eq!(error.api_error_code_override(), None);
        assert!(
            error
                .message()
                .contains("required provider option field 'remote_storage_target_key' is missing")
        );
    }
}
