//! Storage connector definitions for policy configuration and admin actions.
//!
//! Connectors own configuration-time behavior: descriptors, connection field
//! normalization, credential requirements, draft/saved connection tests, and
//! connector-specific admin actions. Runtime object operations remain in
//! `StorageDriver` implementations.
//!
//! 简单说：`StorageConnector` 管“怎么把 policy 配好并告诉管理端这个 driver 能做什么”，
//! `StorageDriver` 管“policy 已经配好后怎么读写对象”。如果一段逻辑需要数据库、
//! OAuth、表单字段、连接测试或策略动作，它通常属于 connector，而不是 driver。

mod alibaba_oss;
mod azure_blob;
mod common;
mod contract;
mod google_drive;
mod huawei_obs;
mod local;
mod localization;
mod models;
mod onedrive;
pub(crate) mod qiniu;
mod remote;
mod s3;
mod sftp;
mod tencent_cos;
mod upload;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::errors::{AsterError, Result};
use crate::runtime::{RemoteProtocolRuntimeState, StorageConnectorRuntimeState};
use aster_drive_model::entities::storage_policy;
use aster_drive_model::types::{StorageCredentialKind, StorageCredentialProvider};
use aster_drive_storage::StorageConnectorActionInvocationError;
use aster_drive_storage::StorageDriver;
#[cfg(test)]
use aster_drive_storage::connector_descriptor::StorageConnectorDescriptor;
use aster_drive_storage::connector_descriptor::{
    StorageConnectorActionEndpoint, StorageConnectorActionKind, StorageConnectorObjectNamingMode,
};

use alibaba_oss::AlibabaOssConnector;
use azure_blob::AzureBlobConnector;
pub(crate) use common::merge_saved_static_credential;
pub use common::unsupported_multipart_error;
use google_drive::GoogleDriveConnector;
use huawei_obs::HuaweiObsConnector;
pub(crate) use local::LocalConnector;
pub use models::{
    ExecuteDraftStorageConnectorActionInput, ExecuteSavedStorageConnectorActionInput,
    StorageConnectionInput, StorageConnectorActionOutput, StorageConnectorActionResult,
    StorageConnectorCredentialInfo, StorageConnectorCredentialInput, StoragePolicyConnectionInput,
    TestDraftStorageConnectorConnectionInput,
};
pub(crate) use models::{
    LocalFilesystemPolicyProjection, RemotePolicyBindingProjection,
    StorageAuthorizationFailureReason, StorageConnectorAuthorizationAudit,
    StorageConnectorAuthorizationCallback, StorageConnectorAuthorizationError,
    StorageConnectorAuthorizationStart, StorageConnectorRuntimeCredential,
    StorageCredentialValidationOutcome, StoragePolicyCleanupDriverSnapshot,
    StoragePolicyCleanupSnapshots,
};
#[cfg(test)]
pub(crate) use onedrive::OneDriveAccountMode;
pub(crate) use onedrive::OneDriveConnector;
use qiniu::QiniuConnector;
use remote::RemoteConnector;
use s3::S3Connector;
use sftp::SftpConnector;
use tencent_cos::TencentCosConnector;
pub use upload::StorageConnectorUploadTransport;

pub(crate) use contract::{
    StorageConnector, StorageConnectorContext, StorageConnectorDriver, StorageConnectorIcon,
    StorageConnectorRegistry,
};

pub(crate) fn builtin_storage_connector_registry() -> Result<StorageConnectorRegistry> {
    StorageConnectorRegistry::new(vec![
        Arc::new(LocalConnector),
        Arc::new(S3Connector),
        Arc::new(AlibabaOssConnector),
        Arc::new(SftpConnector),
        Arc::new(AzureBlobConnector),
        Arc::new(HuaweiObsConnector),
        Arc::new(TencentCosConnector),
        Arc::new(RemoteConnector),
        Arc::new(OneDriveConnector),
        Arc::new(GoogleDriveConnector),
        Arc::new(QiniuConnector),
    ])
}

pub(crate) async fn normalize_connection(
    registry: &StorageConnectorRegistry,
    db: &sea_orm::DatabaseConnection,
    mut input: StoragePolicyConnectionInput,
) -> Result<StoragePolicyConnectionInput> {
    input.storage = normalize_storage_connection(registry, db, input.storage).await?;
    Ok(input)
}

pub(crate) async fn normalize_storage_connection(
    registry: &StorageConnectorRegistry,
    db: &sea_orm::DatabaseConnection,
    mut input: StorageConnectionInput,
) -> Result<StorageConnectionInput> {
    validate_credential_input(
        registry,
        &input.connector_config.connector_id,
        &input.credential,
    )?;
    input.connector_config =
        normalize_connector_config(registry, db, input.connector_config).await?;
    registry
        .require_input_connector(&input.connector_config.connector_id)?
        .validate_connection_credential(&input.connector_config, &input.credential)?;
    Ok(input)
}

pub(crate) async fn normalize_connector_config(
    registry: &StorageConnectorRegistry,
    db: &sea_orm::DatabaseConnection,
    connector_config: aster_drive_storage::ConnectorConfigEnvelope,
) -> Result<aster_drive_storage::ConnectorConfigEnvelope> {
    let connector = registry.require_input_connector(&connector_config.connector_id)?;
    let connector_config = connector.validate_connector_config(&connector_config)?;
    connector
        .validate_config_binding(db, &connector_config)
        .await?;
    Ok(connector_config)
}

/// How the secrets of a cleanup snapshot payload are sealed, for the startup reseal of legacy
/// envelopes (`payload` is the snapshot's connector-specific payload).
// TODO(1.0): legacy storage credential envelope reseal; remove when every supported upgrade path
// starts from a release that seals with MasterKey
pub(crate) enum CleanupSnapshotEnvelope {
    /// The field holds a connector credential ciphertext envelope (JSON) of the policy.
    ConnectorCredential(&'static str),
    /// The field holds a token envelope sealed with this AAD.
    Token(&'static str, String),
}

/// The sealed fields of a cleanup snapshot payload of `connector_id` for `policy_id`; `None`
/// when the payload lacks what the fields are bound to (a remote snapshot without its node id).
// TODO(1.0): legacy storage credential envelope reseal; remove when every supported upgrade path
// starts from a release that seals with MasterKey
pub(crate) fn cleanup_snapshot_envelopes(
    connector_id: &str,
    policy_id: i64,
    payload: &serde_json::Value,
) -> Option<Vec<CleanupSnapshotEnvelope>> {
    let tokens = |aads: Vec<(&'static str, String)>| -> Vec<CleanupSnapshotEnvelope> {
        aads.into_iter()
            .map(|(field, aad)| CleanupSnapshotEnvelope::Token(field, aad))
            .collect()
    };
    Some(match connector_id {
        onedrive::OneDriveConnector::ID => {
            tokens(onedrive::cleanup_snapshot_envelope_aads(policy_id))
        }
        remote::RemoteConnector::ID => {
            let remote_node_id = payload.get("id").and_then(serde_json::Value::as_i64)?;
            tokens(remote::cleanup_snapshot_envelope_aads(
                policy_id,
                remote_node_id,
            ))
        }
        google_drive::GoogleDriveConnector::ID => {
            vec![CleanupSnapshotEnvelope::ConnectorCredential(
                "credential_ciphertext",
            )]
        }
        // Static-secret connectors keep the credential row's envelope as is.
        _ => vec![CleanupSnapshotEnvelope::ConnectorCredential("ciphertext")],
    })
}

pub(crate) fn validate_credential_input(
    registry: &StorageConnectorRegistry,
    connector_id: &aster_drive_storage::ConnectorId,
    credential: &StorageConnectorCredentialInput,
) -> Result<()> {
    registry
        .require_input_connector(connector_id)?
        .validate_credential_input(credential)
}

pub(crate) fn credential_schema_version(
    descriptor: &aster_drive_storage::StorageConnectorDescriptor,
) -> Result<u32> {
    descriptor.credential_schema_version.ok_or_else(|| {
        AsterError::internal_error(format!(
            "storage connector '{}' declares credentials without a credential schema version",
            descriptor.connector_id
        ))
    })
}

pub(crate) fn shared_connector_context<'a>(
    state: &'a (impl StorageConnectorRuntimeState + Sync),
) -> StorageConnectorContext<'a> {
    StorageConnectorContext::new(
        state.writer_db(),
        state.config(),
        state.runtime_config(),
        state.driver_registry(),
        None,
    )
}

pub(crate) fn remote_connector_context<'a>(
    state: &'a (impl RemoteProtocolRuntimeState + Sync),
) -> StorageConnectorContext<'a> {
    StorageConnectorContext::new(
        state.writer_db(),
        state.config(),
        state.runtime_config(),
        state.driver_registry(),
        Some(state.remote_protocol()),
    )
}

pub(crate) fn storage_policy_supports_native_thumbnail(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<bool> {
    Ok(registry
        .require_policy(policy)?
        .descriptor()
        .capabilities
        .storage_native_thumbnail)
}

pub(crate) fn storage_policy_supports_native_media_metadata(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<bool> {
    Ok(registry
        .require_policy(policy)?
        .descriptor()
        .capabilities
        .storage_native_media_metadata)
}

pub(crate) fn ensure_storage_authorization_supported(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<StorageCredentialProvider> {
    let descriptor = registry.require_policy(policy)?.descriptor();
    let starts_authorization = descriptor.actions.iter().any(|action| {
        action.kind == StorageConnectorActionKind::Authorization
            && action
                .endpoints
                .contains(&StorageConnectorActionEndpoint::StartStorageAuthorization)
    });
    let supported_provider = descriptor
        .authorization_provider
        .as_deref()
        .and_then(|provider| provider.parse().ok());
    if starts_authorization && let Some(provider) = supported_provider {
        return Ok(provider);
    }
    Err(crate::errors::AsterError::unsupported_driver(format!(
        "storage credential authorization is not supported for {} storage policies",
        policy.connector_id
    )))
}

/// Gate credential validation through connector-declared actions so credential
/// services never need to know which storage drivers expose validation.
pub(crate) fn ensure_storage_credential_validation_supported(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<(StorageCredentialProvider, StorageCredentialKind)> {
    let descriptor = registry.require_policy(policy)?.descriptor();
    let validates_credential = descriptor.actions.iter().any(|action| {
        action.kind == StorageConnectorActionKind::CredentialValidation
            && action
                .endpoints
                .contains(&StorageConnectorActionEndpoint::ValidateStoragePolicyCredential)
    });
    let supported_provider = descriptor
        .authorization_provider
        .as_deref()
        .and_then(|provider| provider.parse().ok());
    if validates_credential && let Some(provider) = supported_provider {
        return Ok((provider, StorageCredentialKind::OauthDelegated));
    }
    Err(crate::errors::AsterError::unsupported_driver(format!(
        "storage credential validation is not supported for {} storage policies",
        policy.connector_id
    )))
}

pub(crate) async fn persist_credential(
    registry: &StorageConnectorRegistry,
    db: &sea_orm::DatabaseTransaction,
    encryption_key: &str,
    policy_id: i64,
    connector_config: &aster_drive_storage::ConnectorConfigEnvelope,
    credential: StorageConnectorCredentialInput,
) -> Result<()> {
    let connector = registry.require_input_connector(&connector_config.connector_id)?;
    let credential = if let StorageConnectorCredentialInput::Static(input) = credential {
        let descriptor = connector.descriptor();
        if descriptor.credential_mode
            == aster_drive_storage::StorageConnectorCredentialMode::StaticSecret
        {
            if let Some(saved) =
                crate::db::repository::storage_policy_connector_credential_repo::find_by_policy(
                    db, policy_id,
                )
                .await?
            {
                let saved = decode_connector_credential(
                    encryption_key,
                    &saved,
                    &descriptor.connector_id,
                    credential_schema_version(&descriptor)?,
                )?;
                common::merge_saved_static_credential(
                    StorageConnectorCredentialInput::Static(input),
                    saved,
                )?
            } else {
                StorageConnectorCredentialInput::Static(input)
            }
        } else {
            StorageConnectorCredentialInput::Static(input)
        }
    } else {
        credential
    };
    connector.validate_credential_input(&credential)?;
    connector.validate_connection_credential(connector_config, &credential)?;
    connector
        .persist_credential(db, encryption_key, policy_id, connector_config, credential)
        .await
}

pub(crate) async fn persist_static_credential(
    db: &sea_orm::DatabaseTransaction,
    encryption_key: &str,
    policy_id: i64,
    connector_config: &aster_drive_storage::ConnectorConfigEnvelope,
    credential_schema_version: u32,
    values: serde_json::Value,
) -> Result<()> {
    persist_connector_credential_payload(
        db,
        encryption_key,
        policy_id,
        &connector_config.connector_id,
        credential_schema_version,
        &values,
    )
    .await
}

pub(crate) async fn persist_connector_credential_payload<
    C: sea_orm::ConnectionTrait,
    T: serde::Serialize + ?Sized,
>(
    db: &C,
    encryption_key: &str,
    policy_id: i64,
    connector_id: &aster_drive_storage::ConnectorId,
    schema_version: u32,
    payload: &T,
) -> Result<()> {
    let plaintext = serde_json::to_string(payload).map_err(|error| {
        crate::errors::AsterError::validation_error(format!(
            "serialize connector credential payload: {error}"
        ))
    })?;
    let ciphertext =
        crate::services::storage_policy::credential::crypto::encrypt_connector_credential(
            encryption_key,
            policy_id,
            connector_id.as_str(),
            schema_version,
            &plaintext,
        )?;
    let schema_version = i32::try_from(schema_version).map_err(|_| {
        crate::errors::AsterError::validation_error(
            "connector schema version exceeds database range",
        )
    })?;
    crate::db::repository::storage_policy_connector_credential_repo::upsert(
        db,
        policy_id,
        connector_id.as_str().to_string(),
        schema_version,
        ciphertext,
    )
    .await
    .map(|_| ())
}

pub(crate) async fn persist_connector_credential_value<C: sea_orm::ConnectionTrait>(
    db: &C,
    encryption_key: &str,
    record: &aster_drive_model::entities::storage_policy_connector_credential::Model,
    payload: serde_json::Value,
) -> Result<aster_drive_model::entities::storage_policy_connector_credential::Model> {
    let schema_version = u32::try_from(record.schema_version).map_err(|_| {
        crate::errors::AsterError::database_operation(
            "stored connector credential schema version is negative",
        )
    })?;
    let plaintext = serde_json::to_string(&payload).map_err(|error| {
        crate::errors::AsterError::validation_error(format!(
            "serialize connector credential payload: {error}"
        ))
    })?;
    let ciphertext =
        crate::services::storage_policy::credential::crypto::encrypt_connector_credential(
            encryption_key,
            record.policy_id,
            &record.connector_id,
            schema_version,
            &plaintext,
        )?;
    let updated =
        crate::db::repository::storage_policy_connector_credential_repo::update_if_revision(
            db,
            record.policy_id,
            &record.connector_id,
            record.schema_version,
            record.revision,
            ciphertext,
        )
        .await?;
    if !updated {
        return Err(crate::errors::AsterError::database_operation(
            "storage connector credential changed concurrently; retry the operation",
        ));
    }
    crate::db::repository::storage_policy_connector_credential_repo::find_by_policy(
        db,
        record.policy_id,
    )
    .await?
    .ok_or_else(|| {
        crate::errors::AsterError::record_not_found(
            "storage policy connector credential after revision update",
        )
    })
}

/// Commit a connector's authorization result inside the caller's transaction.
///
/// Every delegated connector retains its flow-start application revision until
/// the final write. Checking it only around the provider
/// HTTP request leaves a race where an administrator's newer application/grant
/// can be overwritten before persistence. CAS also handles a writer racing the
/// authoritative row read below; no provider payload is interpreted here.
pub(crate) async fn persist_authorization_callback(
    db: &sea_orm::DatabaseTransaction,
    encryption_key: &str,
    policy: &aster_drive_model::entities::storage_policy::Model,
    descriptor: &aster_drive_storage::StorageConnectorDescriptor,
    credential_payload: serde_json::Value,
    expected_credential_revision: i64,
) -> Result<aster_drive_model::entities::storage_policy_connector_credential::Model> {
    let policy_id = policy.id;
    // Match policy edits' lock order: policy row, then credential CAS. A plain
    // read under READ COMMITTED would allow a storage-only edit between the
    // comparison below and credential publication. Require a real transaction
    // so PostgreSQL/MySQL hold this lock through commit; SQLite rejects stale
    // snapshot promotion instead of silently committing a stale write.
    let current_policy = crate::db::repository::policy_repo::lock_by_id(db, policy_id).await?;
    if current_policy.connector_id != policy.connector_id
        || current_policy.storage_config != policy.storage_config
    {
        return Err(crate::errors::AsterError::database_operation(
            "storage policy changed during authorization; restart authorization",
        ));
    }
    let current = crate::db::repository::storage_policy_connector_credential_repo::find_by_policy(
        db, policy_id,
    )
    .await?
    .filter(|row| {
        row.revision == expected_credential_revision
            && row.connector_id == descriptor.connector_id.as_str()
            && u32::try_from(row.schema_version).ok() == descriptor.credential_schema_version
    })
    .ok_or_else(|| {
        crate::errors::AsterError::database_operation(
            "storage credential changed during authorization; restart authorization",
        )
    })?;
    persist_connector_credential_value(db, encryption_key, &current, credential_payload).await
}

pub(crate) fn decode_typed_connector_credential<T: serde::de::DeserializeOwned>(
    encryption_key: &str,
    record: &aster_drive_model::entities::storage_policy_connector_credential::Model,
    connector_id: &aster_drive_storage::ConnectorId,
    schema_version: u32,
) -> Result<T> {
    let values = decode_connector_credential(encryption_key, record, connector_id, schema_version)?;
    serde_json::from_value(values).map_err(|error| {
        crate::errors::AsterError::database_operation(format!(
            "stored connector credential payload does not match schema: {error}"
        ))
    })
}

pub(crate) fn decode_connector_credential(
    encryption_key: &str,
    record: &aster_drive_model::entities::storage_policy_connector_credential::Model,
    connector_id: &aster_drive_storage::ConnectorId,
    schema_version: u32,
) -> Result<serde_json::Value> {
    let expected_schema_version = i32::try_from(schema_version).map_err(|_| {
        crate::errors::AsterError::database_operation(
            "connector schema version exceeds database range",
        )
    })?;
    if record.connector_id != connector_id.as_str() {
        return Err(crate::errors::AsterError::database_operation(
            "stored credential connector id does not match storage policy",
        ));
    }
    if record.schema_version != expected_schema_version {
        return Err(crate::errors::AsterError::database_operation(
            "stored static credential schema version does not match connector descriptor",
        ));
    }
    let plaintext =
        crate::services::storage_policy::credential::crypto::decrypt_connector_credential(
            encryption_key,
            record.policy_id,
            connector_id.as_str(),
            schema_version,
            &record.ciphertext,
        )?;
    serde_json::from_str(&plaintext).map_err(|error| {
        crate::errors::AsterError::database_operation(format!(
            "stored connector credential payload is invalid JSON: {error}"
        ))
    })
}

pub(crate) async fn test_draft_connection<S: RemoteProtocolRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    input: TestDraftStorageConnectorConnectionInput,
) -> Result<()> {
    let context = remote_connector_context(state);
    let connector_id = input
        .connection
        .storage
        .connector_config
        .connector_id
        .clone();
    registry
        .require_input_connector(&connector_id)?
        .test_draft_connection(&context, input)
        .await
}

pub(crate) async fn test_saved_connection<S: StorageConnectorRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    policy: &storage_policy::Model,
) -> Result<()> {
    registry
        .require_policy(policy)?
        .test_saved_connection(&shared_connector_context(state), policy)
        .await
}

pub(crate) async fn execute_saved_action<S: StorageConnectorRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    policy: &storage_policy::Model,
    input: ExecuteSavedStorageConnectorActionInput,
) -> Result<StorageConnectorActionResult> {
    let connector = registry.require_policy(policy)?;
    let descriptor = connector.descriptor();
    let mut input = input;
    input.values = aster_drive_storage::normalize_storage_connector_custom_action_invocation(
        &descriptor,
        &input.action_id,
        StorageConnectorActionEndpoint::ExecuteSavedStoragePolicyAction,
        &input.values,
    )
    .map_err(map_action_invocation_error)?;
    connector
        .execute_saved_action(&shared_connector_context(state), policy, input)
        .await
}

pub(crate) async fn execute_draft_action<S: RemoteProtocolRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    input: ExecuteDraftStorageConnectorActionInput,
) -> Result<StorageConnectorActionResult> {
    let connector_id = input
        .connection
        .storage
        .connector_config
        .connector_id
        .clone();
    let connector = registry.require_input_connector(&connector_id)?;
    let descriptor = connector.descriptor();
    let mut input = input;
    input.values = aster_drive_storage::normalize_storage_connector_custom_action_invocation(
        &descriptor,
        &input.action_id,
        StorageConnectorActionEndpoint::ExecuteDraftStoragePolicyAction,
        &input.values,
    )
    .map_err(map_action_invocation_error)?;
    input.connection.behavior = input.connection.behavior.normalized();
    connector.validate_policy_behavior(&input.connection.behavior)?;
    connector
        .execute_draft_action(&remote_connector_context(state), input)
        .await
}

fn map_action_invocation_error(
    error: StorageConnectorActionInvocationError,
) -> crate::errors::AsterError {
    let code = match &error {
        StorageConnectorActionInvocationError::Unsupported { .. } => {
            crate::api::api_error_code::ApiErrorCode::PolicyActionUnsupported
        }
        StorageConnectorActionInvocationError::InvalidInput(_) => {
            crate::api::api_error_code::ApiErrorCode::PolicyActionParameterInvalid
        }
    };
    crate::errors::validation_error_with_code(code, error.to_string())
}

pub(crate) fn resolve_policy_upload_transport(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<StorageConnectorUploadTransport> {
    registry.require_policy(policy)?.upload_transport(policy)
}

pub(crate) fn resolve_policy_behavior(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<aster_drive_storage::StoragePolicyBehaviorConfig> {
    registry.require_policy(policy)?.policy_behavior(policy)
}

pub(crate) fn resolve_local_filesystem_projection(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<Option<LocalFilesystemPolicyProjection>> {
    registry
        .require_policy(policy)?
        .local_filesystem_projection(policy)
}

pub(crate) fn resolve_remote_policy_binding(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<Option<RemotePolicyBindingProjection>> {
    registry
        .require_policy(policy)?
        .remote_binding_projection(policy)
}

pub(crate) fn resolve_remote_policy_binding_from_config(
    connector_config: &aster_drive_storage::ConnectorConfigEnvelope,
) -> Result<Option<RemotePolicyBindingProjection>> {
    if connector_config.connector_id.as_str() != RemoteConnector::ID {
        return Ok(None);
    }
    RemoteConnector::binding_projection_from_config(connector_config).map(Some)
}

pub(crate) fn resolve_policy_object_naming(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<StorageConnectorObjectNamingMode> {
    registry.object_naming(policy)
}

pub(crate) fn direct_download_enabled(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<bool> {
    registry
        .require_policy(policy)?
        .direct_download_enabled(policy)
}

pub(crate) fn presigned_download_requires_filename_match(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
) -> Result<bool> {
    registry
        .require_policy(policy)?
        .presigned_download_requires_filename_match(policy)
}

pub(crate) fn credential_info(
    registry: &StorageConnectorRegistry,
    config: &crate::config::Config,
    policy: &storage_policy::Model,
    credential: &aster_drive_model::entities::storage_policy_connector_credential::Model,
) -> Result<Option<StorageConnectorCredentialInfo>> {
    registry
        .require_policy(policy)?
        .credential_info(config, credential)
}

pub(crate) fn credential_validation_failure_payload(
    registry: &StorageConnectorRegistry,
    config: &crate::config::Config,
    policy: &storage_policy::Model,
    credential: &aster_drive_model::entities::storage_policy_connector_credential::Model,
    error_kind: Option<aster_drive_storage::StorageErrorKind>,
    reason: &str,
) -> Result<Option<serde_json::Value>> {
    registry
        .require_policy(policy)?
        .credential_validation_failure_payload(config, credential, error_kind, reason)
}

pub(crate) async fn validate_credential(
    registry: &StorageConnectorRegistry,
    persistence: &crate::services::storage_policy::credential::OauthCredentialPersistence,
    config: &crate::config::Config,
    policy: &storage_policy::Model,
    credential: &aster_drive_model::entities::storage_policy_connector_credential::Model,
) -> Result<StorageCredentialValidationOutcome> {
    registry
        .require_policy(policy)?
        .validate_credential(persistence, config, policy, credential)
        .await
}

pub(crate) fn streaming_direct_upload_eligible(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
    declared_size: i64,
) -> Result<bool> {
    Ok(resolve_policy_upload_transport(registry, policy)?
        .supports_streaming_direct_upload(policy, declared_size))
}

pub(crate) async fn cleanup_snapshot_for_policy<S: StorageConnectorRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    policy: &storage_policy::Model,
) -> Result<Option<StoragePolicyCleanupDriverSnapshot>> {
    registry
        .require_policy(policy)?
        .cleanup_snapshot_for_policy(&shared_connector_context(state), policy)
        .await
}

pub(crate) fn can_create_cleanup_task_with_snapshot(
    registry: &StorageConnectorRegistry,
    policy: &storage_policy::Model,
    driver_snapshot: &Option<StoragePolicyCleanupDriverSnapshot>,
) -> Result<bool> {
    Ok(!registry.require_policy(policy)?.cleanup_snapshot_required() || driver_snapshot.is_some())
}

pub(crate) async fn build_cleanup_driver<S: RemoteProtocolRuntimeState + Sync>(
    registry: &StorageConnectorRegistry,
    state: &S,
    policy: &storage_policy::Model,
    snapshots: StoragePolicyCleanupSnapshots<'_>,
) -> Result<Arc<dyn StorageDriver>> {
    registry
        .require_policy(policy)?
        .build_cleanup_driver(&remote_connector_context(state), policy, snapshots)
        .await
}
