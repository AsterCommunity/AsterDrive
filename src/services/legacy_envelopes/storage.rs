//! Storage credentials, sealed under `auth.storage_credential_secret_key`: the storage policy
//! connector credentials, the remote storage target credentials and the credential snapshots of
//! pending storage cleanup tasks (persistent), plus the pending storage authorizations and the
//! in-progress provider uploads (short-lived, listed only).

use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use serde_json::Value;

use aster_drive_model::entities::{
    background_task, remote_storage_target_credential, storage_policy_connector_credential,
};

use super::{
    EnvelopeKeys, EnvelopeSource, Resealed, RowReseal, ShortLivedSource, finish, list_short_lived,
    reseal_source,
};
use crate::config::AuthConfig;
use crate::config::auth_secrets::MasterKeySetting;
use crate::db::repository::legacy_envelope_repo;
use crate::errors::Result;
use crate::services::storage_policy::credential::crypto::{
    STORAGE_CREDENTIAL_CONTEXT, reseal_connector_credential,
};
use crate::storage::connectors::{CleanupSnapshotEnvelope, cleanup_snapshot_envelopes};

/// Reseals the storage credential envelopes; see the parent module.
pub(super) async fn reseal(
    db: &DatabaseConnection,
    auth: &AuthConfig,
    now: DateTime<Utc>,
) -> Result<()> {
    let keys = EnvelopeKeys::new(
        auth,
        MasterKeySetting::StorageCredential,
        STORAGE_CREDENTIAL_CONTEXT,
    )?;
    let reports = [
        reseal_source(db, &keys, &ConnectorCredentials).await?,
        reseal_source(db, &keys, &RemoteTargetCredentials).await?,
        reseal_source(db, &keys, &CleanupTasks).await?,
    ];
    let short_lived = [
        list_short_lived(db, &keys, &PendingAuthorizations { now }).await?,
        list_short_lived(db, &keys, &ProviderUploads).await?,
    ];
    finish(&keys, &reports, &short_lived)
}

/// Storage policy connector credentials.
pub(super) struct ConnectorCredentials;

impl EnvelopeSource for ConnectorCredentials {
    type Row = storage_policy_connector_credential::Model;

    const NAME: &'static str = "storage_policy_connector_credentials";
    const ID_NAME: &'static str = "policy_id";
    const PERSISTENT: bool = true;
    const UNREADABLE_ADVICE: &'static str = "enter the credentials of these storage policies again";

    async fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<Self::Row>> {
        legacy_envelope_repo::connector_credentials_after(db, after_id, limit).await
    }

    fn id(row: &Self::Row) -> i64 {
        row.id
    }

    fn reported_id(row: &Self::Row) -> i64 {
        row.policy_id
    }

    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>> {
        Ok(reseal_connector_credential(keys, row.policy_id, &row.ciphertext)?.into())
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> Result<bool> {
        legacy_envelope_repo::replace_connector_credential(db, row.id, &row.ciphertext, replacement)
            .await
    }
}

/// Remote storage target credentials (a follower's own targets), sealed like connector
/// credentials with the target as owner.
pub(super) struct RemoteTargetCredentials;

impl EnvelopeSource for RemoteTargetCredentials {
    type Row = remote_storage_target_credential::Model;

    const NAME: &'static str = "remote_storage_target_credentials";
    const ID_NAME: &'static str = "target_id";
    const PERSISTENT: bool = true;
    const UNREADABLE_ADVICE: &'static str =
        "enter the credentials of these remote storage targets again";

    async fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<Self::Row>> {
        legacy_envelope_repo::remote_target_credentials_after(db, after_id, limit).await
    }

    fn id(row: &Self::Row) -> i64 {
        row.id
    }

    fn reported_id(row: &Self::Row) -> i64 {
        row.target_id
    }

    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>> {
        Ok(reseal_connector_credential(keys, row.target_id, &row.ciphertext)?.into())
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> Result<bool> {
        legacy_envelope_repo::replace_remote_target_credential(
            db,
            row.id,
            &row.ciphertext,
            replacement,
        )
        .await
    }
}

/// What an operator does about cleanup tasks whose credentials cannot be opened: no endpoint
/// cancels or deletes one task, so they fail when they run and are removed in bulk.
const CLEANUP_TASK_REMOVAL: &str = "these storage cleanup tasks fail when they run, as their \
     credentials cannot be opened; then remove them with the administrator task cleanup (kind \
     storage_policy_temp_cleanup, status failed; one status per call, and leaving the status out \
     also removes succeeded tasks). It removes every task of that kind and status finished \
     before the chosen cutoff, and the temporary objects those tasks would have deleted stay at \
     the provider";

/// What an operator does about cleanup tasks written before v0.5.0.
const PRE_CONNECTOR_TASK: &str = "these storage cleanup tasks were written before v0.5.0 in a \
     format no release can run, and hold no secret to reseal; they fail when they run. Then \
     remove them with the administrator task cleanup (kind storage_policy_temp_cleanup, status \
     failed; one status per call, and leaving the status out also removes succeeded tasks). It \
     removes every task of that kind and status finished before the chosen cutoff, and the \
     temporary objects those tasks would have deleted stay at the provider";

/// Storage cleanup tasks that may still run, including failed and canceled ones an administrator
/// can retry: their credential snapshot lets the cleanup reach the provider after the policy is
/// gone, so an unreadable one leaves provider objects behind.
pub(super) struct CleanupTasks;

impl EnvelopeSource for CleanupTasks {
    type Row = background_task::Model;

    const NAME: &'static str = "background_tasks (storage cleanup credential snapshots)";
    const ID_NAME: &'static str = "task_id";
    const PERSISTENT: bool = true;
    const UNREADABLE_ADVICE: &'static str = CLEANUP_TASK_REMOVAL;

    async fn page(
        &self,
        db: &DatabaseConnection,
        after_id: i64,
        limit: u64,
    ) -> Result<Vec<Self::Row>> {
        legacy_envelope_repo::pending_storage_cleanup_tasks_after(db, after_id, limit).await
    }

    fn id(row: &Self::Row) -> i64 {
        row.id
    }

    fn reported_id(row: &Self::Row) -> i64 {
        row.id
    }

    /// A task written before v0.5.0 (#469): its policy snapshot names a driver type and no
    /// connector. No release since can run it, and it holds no secret to reseal.
    // TODO(1.0): listing of pre-v0.5 cleanup tasks; remove with the legacy envelope reseal.
    fn obsolete(&self, row: &Self::Row) -> Option<&'static str> {
        let payload = serde_json::from_str::<Value>(row.payload_json.as_ref()).ok()?;
        let policy = payload.get("policy")?;
        (policy.get("driver_type").is_some() && policy.get("connector_id").is_none())
            .then_some(PRE_CONNECTOR_TASK)
    }

    fn reseal(&self, keys: &EnvelopeKeys, row: &Self::Row) -> Result<RowReseal<String>> {
        let Ok(mut payload) = serde_json::from_str::<Value>(row.payload_json.as_ref()) else {
            return Ok(RowReseal::Malformed);
        };
        let Some(policy_id) = payload.pointer("/policy/id").and_then(Value::as_i64) else {
            return Ok(RowReseal::Current);
        };
        let Some(snapshot) = payload
            .get_mut("driver_snapshot")
            .filter(|snapshot| !snapshot.is_null())
        else {
            return Ok(RowReseal::Current);
        };
        let Some(connector_id) = snapshot
            .get("connector_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Ok(RowReseal::Malformed);
        };
        let Some(snapshot_payload) = snapshot.get_mut("payload") else {
            return Ok(RowReseal::Malformed);
        };
        match reseal_snapshot(keys, &connector_id, policy_id, snapshot_payload)? {
            RowReseal::Replace(()) => Ok(RowReseal::Replace(payload.to_string())),
            RowReseal::Current => Ok(RowReseal::Current),
            RowReseal::Unreadable => Ok(RowReseal::Unreadable),
            RowReseal::Malformed => Ok(RowReseal::Malformed),
        }
    }

    async fn replace(
        &self,
        db: &DatabaseConnection,
        row: &Self::Row,
        replacement: &str,
    ) -> Result<bool> {
        legacy_envelope_repo::replace_task_payload(
            db,
            row.id,
            row.payload_json.as_ref(),
            replacement,
        )
        .await
    }
}

/// Reseals every sealed field of a connector's cleanup snapshot payload in place.
pub(super) fn reseal_snapshot(
    keys: &EnvelopeKeys,
    connector_id: &str,
    policy_id: i64,
    payload: &mut Value,
) -> Result<RowReseal<()>> {
    let Some(envelopes) = cleanup_snapshot_envelopes(connector_id, policy_id, payload) else {
        return Ok(RowReseal::Malformed);
    };
    let mut changed = false;
    for envelope in envelopes {
        let (field, resealed) = match &envelope {
            CleanupSnapshotEnvelope::ConnectorCredential(field) => {
                let Some(sealed) = payload.get(*field).and_then(Value::as_str) else {
                    continue;
                };
                (
                    *field,
                    reseal_connector_credential(keys, policy_id, sealed)?,
                )
            }
            CleanupSnapshotEnvelope::Token(field, aad) => {
                let Some(sealed) = payload.get(*field).and_then(Value::as_str) else {
                    continue;
                };
                (*field, keys.reseal(aad.as_bytes(), sealed)?)
            }
        };
        match resealed {
            Resealed::Current => {}
            Resealed::Replaced(sealed) => {
                payload[field] = Value::String(sealed);
                changed = true;
            }
            Resealed::Unreadable => return Ok(RowReseal::Unreadable),
            Resealed::Malformed => return Ok(RowReseal::Malformed),
        }
    }
    Ok(if changed {
        RowReseal::Replace(())
    } else {
        RowReseal::Current
    })
}

/// Storage authorizations still pending: they expire within minutes.
pub(super) struct PendingAuthorizations {
    /// Authorizations expired at this time are no longer pending.
    pub(super) now: DateTime<Utc>,
}

impl ShortLivedSource for PendingAuthorizations {
    const NAME: &'static str = "storage_policy_authorization_flows";
    const ID_NAME: &'static str = "authorization id";
    const ADVICE: &'static str = "storage provider authorizations started before the upgrade may \
                                  fail; start them again from the storage policy";

    async fn in_progress_ids(&self, db: &DatabaseConnection) -> Result<Vec<String>> {
        Ok(
            legacy_envelope_repo::pending_storage_authorization_ids(db, self.now)
                .await?
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
        )
    }
}

/// In-progress uploads holding sealed provider session state.
pub(super) struct ProviderUploads;

impl ShortLivedSource for ProviderUploads {
    const NAME: &'static str = "upload_sessions";
    const ID_NAME: &'static str = "upload session id";
    const ADVICE: &'static str = "provider uploads started before the upgrade may fail to resume \
                                  or complete; upload those files again";

    async fn in_progress_ids(&self, db: &DatabaseConnection) -> Result<Vec<String>> {
        legacy_envelope_repo::in_progress_provider_upload_ids(db).await
    }
}
