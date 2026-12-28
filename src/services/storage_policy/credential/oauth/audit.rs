use std::sync::Arc;

use aster_forge_audit::{AuditLogCreate, AuditRecordError, AuditWriter};
use aster_forge_utils::idempotency_key::IdempotencyKey;

use crate::runtime::SharedRuntimeState;
use crate::services::ops::audit::{self, AuditContext};
use aster_drive_model::types::{AuditAction, AuditEntityType, StorageCredentialProvider};

pub(crate) const OAUTH_AUDIT_ACTION_NAME: &str = "storage_credential_oauth";
pub(crate) const OAUTH_AUDIT_RESULT_SUCCESS: &str = "success";
pub(crate) const OAUTH_AUDIT_RESULT_FAILED: &str = "failed";
pub(crate) const OAUTH_AUDIT_RESULT_RECOVERED: &str = "recovered";
pub(crate) const OAUTH_AUDIT_EVENT_AUTHORIZATION_STARTED: &str = "authorization_started";
pub(crate) const OAUTH_AUDIT_EVENT_AUTHORIZATION_COMPLETED: &str = "authorization_completed";
pub(crate) const OAUTH_AUDIT_EVENT_AUTHORIZATION_FAILED: &str = "authorization_failed";
pub(crate) const OAUTH_AUDIT_EVENT_CREDENTIAL_REFRESHED: &str = "credential_refreshed";
pub(crate) const OAUTH_AUDIT_EVENT_REAUTH_REQUIRED: &str = "reauth_required";

#[derive(Clone, Debug, Default)]
pub(crate) struct StorageCredentialOauthAuditDetails<'a> {
    pub(crate) event: &'a str,
    pub(crate) result: &'a str,
    pub(crate) policy_id: Option<i64>,
    pub(crate) connector_id: Option<&'a str>,
    pub(crate) provider: Option<StorageCredentialProvider>,
    pub(crate) reason: Option<&'a str>,
    pub(crate) fields: Option<&'a serde_json::Map<String, serde_json::Value>>,
}

pub(crate) fn storage_credential_oauth_audit_details(
    input: StorageCredentialOauthAuditDetails<'_>,
) -> serde_json::Value {
    let mut details = serde_json::json!({
        "action": OAUTH_AUDIT_ACTION_NAME,
        "used_draft_values": false,
        "mutates_remote_state": false,
        "oauth_event": input.event,
        "result": input.result,
    });
    if let Some(object) = details.as_object_mut() {
        if let Some(policy_id) = input.policy_id {
            object.insert("policy_id".to_string(), serde_json::Value::from(policy_id));
        }
        if let Some(connector_id) = input.connector_id {
            object.insert(
                "connector_id".to_string(),
                serde_json::Value::String(connector_id.to_string()),
            );
        }
        if let Some(provider) = input.provider {
            object.insert(
                "provider".to_string(),
                serde_json::Value::String(provider.as_str().to_string()),
            );
        }
        if let Some(reason) = input.reason {
            object.insert(
                "reason".to_string(),
                serde_json::Value::String(reason.to_string()),
            );
        }
        if let Some(fields) = input.fields {
            for (key, value) in fields {
                object.insert(key.to_string(), value.clone());
            }
        }
    }
    details
}

pub(crate) async fn log_storage_credential_oauth_audit(
    state: &impl SharedRuntimeState,
    ctx: &AuditContext,
    details: StorageCredentialOauthAuditDetails<'_>,
) {
    let policy_id = details.policy_id;
    audit::log_with_details(
        state,
        ctx,
        AuditAction::AdminTriggerStorageAction,
        AuditEntityType::StoragePolicy,
        policy_id,
        None,
        || Some(storage_credential_oauth_audit_details(details)),
    )
    .await;
}

/// What a storage credential token provider persists through: its rotated tokens on `db`, its
/// OAuth audit through the node's best-effort `audit_writer`.
#[derive(Clone)]
pub struct OauthCredentialPersistence {
    /// The writer connection.
    pub(crate) db: sea_orm::DatabaseConnection,
    /// The node's best-effort audit writer, the one [`audit::log`] uses.
    pub(crate) audit_writer: Arc<AuditWriter>,
}

impl OauthCredentialPersistence {
    /// The writer connection and audit writer of a running node.
    pub fn of(state: &impl SharedRuntimeState) -> Self {
        Self {
            db: state.writer_db().clone(),
            audit_writer: state.audit_writer().clone(),
        }
    }
}

fn oauth_audit_request(
    user_id: i64,
    details: StorageCredentialOauthAuditDetails<'_>,
) -> std::result::Result<AuditLogCreate, aster_forge_utils::idempotency_key::IdempotencyKeyError> {
    Ok(AuditLogCreate {
        idempotency_key: IdempotencyKey::parse(&uuid::Uuid::new_v4().to_string())?,
        user_id,
        action: AuditAction::AdminTriggerStorageAction.as_str().to_string(),
        entity_type: AuditEntityType::StoragePolicy.as_str().to_string(),
        entity_id: details.policy_id,
        entity_name: None,
        details: Some(storage_credential_oauth_audit_details(details).to_string()),
        ip_address: None,
        user_agent: None,
    })
}

/// Records a storage credential OAuth event from a connector's token provider through the
/// best-effort audit writer. A rejected record is logged and the provider's operation continues.
pub(crate) async fn write_storage_credential_oauth_audit(
    persistence: &OauthCredentialPersistence,
    user_id: i64,
    details: StorageCredentialOauthAuditDetails<'_>,
) {
    let request = match oauth_audit_request(user_id, details) {
        Ok(request) => request,
        Err(error) => {
            tracing::warn!(?error, "storage credential OAuth audit key refused");
            return;
        }
    };
    if let Err(error) = persistence.audit_writer.record(request).await {
        match error {
            AuditRecordError::Invalid { field, problem } => tracing::warn!(
                %field,
                %problem,
                "storage credential OAuth audit record rejected: invalid fields"
            ),
            AuditRecordError::Clock(problem) => tracing::warn!(
                %problem,
                "storage credential OAuth audit record rejected: unstorable clock time"
            ),
            AuditRecordError::NotRunning => {
                tracing::warn!("storage credential OAuth audit record rejected: writer not running")
            }
            AuditRecordError::Full => {
                tracing::warn!("storage credential OAuth audit record rejected: writer full")
            }
            AuditRecordError::DirectFailed(failure) => tracing::error!(
                class = ?failure.class,
                "storage credential OAuth audit direct write failed; record retained for reconciliation"
            ),
            AuditRecordError::DirectPending => tracing::warn!(
                "storage credential OAuth audit direct write not confirmed yet; record retained for reconciliation"
            ),
        }
    }
}
