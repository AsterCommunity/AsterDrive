use aster_forge_db::clock::WaitBound;
use aster_forge_db::transaction;
use sea_orm::Set;

use crate::db::repository::remote_storage_target_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::FollowerRuntimeState;
use crate::storage::remote_protocol::{
    RemoteCreateStorageTargetRequest, RemoteStorageTargetInfo, RemoteUpdateStorageTargetRequest,
};
use aster_drive_model::entities::{master_binding, remote_storage_target};

use super::normalization::{new_target_key, normalize_create_input, normalize_update_input};
use super::reconciliation::reconcile_target;

/// Lists follower-owned storage targets for a master binding.
pub async fn list<S: FollowerRuntimeState>(
    state: &S,
    binding: &master_binding::Model,
) -> Result<Vec<RemoteStorageTargetInfo>> {
    remote_storage_target_repo::find_all_by_binding(state.writer_db(), binding.id)
        .await?
        .into_iter()
        .map(TryInto::try_into)
        .collect()
}

/// Create a follower-owned connector target and encrypted credential record in one transaction.
pub async fn create<S: FollowerRuntimeState>(
    state: &S,
    binding: &master_binding::Model,
    input: RemoteCreateStorageTargetRequest,
) -> Result<RemoteStorageTargetInfo> {
    let normalized = normalize_create_input(state, input).await?;
    let connection = normalized.connection.ok_or_else(|| {
        AsterError::internal_error("normalized remote storage target has no connection")
    })?;
    let connector_id = connection.connector_config.connector_id.clone();
    let connector_config = encode_connector_config(&connection.connector_config)?;
    let target_id = transaction::with_transaction(state.writer_db(), async |txn| {
        let now = state
            .clock()
            .now_unlocked(WaitBound::RowLocksOf("a remote storage target transaction"))?;
        let created = remote_storage_target_repo::create(
            txn,
            remote_storage_target::ActiveModel {
                master_binding_id: Set(binding.id),
                target_key: Set(new_target_key()),
                name: Set(normalized.name),
                connector_id: Set(Some(connector_id.to_string())),
                connector_config: Set(Some(connector_config)),
                desired_revision: Set(1),
                applied_revision: Set(0),
                last_error: Set(String::new()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await?;
        persist_credential(state, txn, created.id, &connection).await?;
        Ok::<_, AsterError>(created.id)
    })
    .await?;
    let target = remote_storage_target_repo::find_by_id(state.writer_db(), target_id).await?;
    reconcile_target(state, target).await?.try_into()
}

/// Updates a follower-owned storage target: bumps the desired revision,
/// replaces the connector configuration when a connection is supplied, and
/// re-encrypts credentials — dropping stale ones when the connector changes.
/// Fails if the resulting state cannot be reconciled.
pub async fn update<S: FollowerRuntimeState>(
    state: &S,
    binding: &master_binding::Model,
    target_key: &str,
    input: RemoteUpdateStorageTargetRequest,
) -> Result<RemoteStorageTargetInfo> {
    let existing = find_target_or_err(state, binding.id, target_key).await?;
    let normalized = normalize_update_input(state, &existing, input).await?;

    let target_id = transaction::with_transaction(state.writer_db(), async |txn| {
        let now = state
            .clock()
            .now_unlocked(WaitBound::RowLocksOf("a remote storage target transaction"))?;
        let mut active: remote_storage_target::ActiveModel = existing.clone().into();
        active.name = Set(normalized.name);
        if let Some(connection) = normalized.connection.as_ref() {
            active.connector_id = Set(Some(connection.connector_config.connector_id.to_string()));
            active.connector_config =
                Set(Some(encode_connector_config(&connection.connector_config)?));
        }
        active.desired_revision =
            Set(existing.desired_revision.checked_add(1).ok_or_else(|| {
                AsterError::internal_error("remote storage target desired_revision overflow")
            })?);
        active.updated_at = Set(now);
        let updated = remote_storage_target_repo::update(txn, active).await?;
        if let Some(connection) = normalized.connection.as_ref() {
            if existing.connector_id.as_deref()
                != Some(connection.connector_config.connector_id.as_str())
            {
                crate::db::repository::remote_storage_target_credential_repo::delete_by_target(
                    txn, updated.id,
                )
                .await?;
            }
            persist_credential(state, txn, updated.id, connection).await?;
        }
        Ok::<_, AsterError>(updated.id)
    })
    .await?;
    let target = remote_storage_target_repo::find_by_id(state.writer_db(), target_id).await?;
    reconcile_target(state, target).await?.try_into()
}

/// Deletes a follower-owned storage target by target key and returns the
/// removed target's info; the master binding is unaffected.
pub async fn delete<S: FollowerRuntimeState>(
    state: &S,
    binding: &master_binding::Model,
    target_key: &str,
) -> Result<RemoteStorageTargetInfo> {
    let existing = find_target_or_err(state, binding.id, target_key).await?;
    tracing::debug!(
        binding_id = binding.id,
        target_key = %existing.target_key,
        "deleting managed remote storage target"
    );
    remote_storage_target_repo::delete_by_binding_and_target_key(
        state.writer_db(),
        binding.id,
        &existing.target_key,
    )
    .await?;
    tracing::info!(
        binding_id = binding.id,
        target_key = %existing.target_key,
        "deleted managed remote storage target"
    );
    existing.try_into()
}

async fn find_target_or_err<S: FollowerRuntimeState>(
    state: &S,
    master_binding_id: i64,
    target_key: &str,
) -> Result<remote_storage_target::Model> {
    remote_storage_target_repo::find_by_binding_and_target_key(
        state.writer_db(),
        master_binding_id,
        target_key,
    )
    .await?
    .ok_or_else(|| AsterError::record_not_found(format!("remote_storage_target '{target_key}'")))
}

fn encode_connector_config(
    config: &aster_drive_storage::ConnectorConfigEnvelope,
) -> Result<String> {
    aster_drive_storage::encode_connector_config(
        config.connector_id.clone(),
        config.schema_version,
        &config.values,
    )
    .map_err(|error| AsterError::internal_error(format!("serialize connector config: {error}")))
}

async fn persist_credential<S: FollowerRuntimeState>(
    state: &S,
    txn: &sea_orm::DatabaseTransaction,
    target_id: i64,
    connection: &crate::storage::StorageConnectionInput,
) -> Result<()> {
    let now = state
        .clock()
        .now_unlocked(WaitBound::RowLocksOf("a remote storage target transaction"))?;
    let connector = state
        .driver_registry()
        .connectors()
        .require_remote_target_connector(&connection.connector_config.connector_id)?;
    match &connection.credential {
        crate::storage::StorageConnectorCredentialInput::None => {
            crate::db::repository::remote_storage_target_credential_repo::delete_by_target(
                txn, target_id,
            )
            .await
        }
        crate::storage::StorageConnectorCredentialInput::Static(values) => {
            let schema_version = connector
                .descriptor()
                .credential_schema_version
                .ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "storage connector '{}' has no credential schema version",
                        connection.connector_config.connector_id
                    ))
                })?;
            let plaintext = serde_json::to_string(values).map_err(|error| {
                AsterError::internal_error(format!("serialize connector credential: {error}"))
            })?;
            let ciphertext =
                crate::services::storage_policy::credential::crypto::encrypt_connector_credential(
                    state
                        .config()
                        .auth
                        .envelope_sealer(crate::config::MasterKeySetting::StorageCredential),
                    target_id,
                    connection.connector_config.connector_id.as_str(),
                    schema_version,
                    &plaintext,
                )?;
            let schema_version = i32::try_from(schema_version).map_err(|_| {
                AsterError::validation_error(
                    "connector credential schema version exceeds database range",
                )
            })?;
            crate::db::repository::remote_storage_target_credential_repo::upsert(
                txn,
                target_id,
                connection.connector_config.connector_id.to_string(),
                schema_version,
                ciphertext,
                now,
            )
            .await
            .map(|_| ())
        }
        crate::storage::StorageConnectorCredentialInput::AuthorizationApplication(_) => {
            Err(AsterError::validation_error(
                "remote storage targets do not support authorization application credentials",
            ))
        }
    }
}
