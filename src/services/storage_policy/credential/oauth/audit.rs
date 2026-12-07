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
    if let Some(policy_id) = input.policy_id {
        details["policy_id"] = serde_json::Value::from(policy_id);
    }
    if let Some(connector_id) = input.connector_id {
        details["connector_id"] = serde_json::Value::String(connector_id.to_string());
    }
    if let Some(provider) = input.provider {
        details["provider"] = serde_json::Value::String(provider.as_str().to_string());
    }
    if let Some(reason) = input.reason {
        details["reason"] = serde_json::Value::String(reason.to_string());
    }
    if let Some(fields) = input.fields {
        for (key, value) in fields {
            details[key] = value.clone();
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
    audit::log_with_writer_and_config(
        state.audit_writer(),
        state.runtime_config(),
        audit::AuditLogInput {
            ctx,
            action: audit::AuditAction::AdminTriggerStorageAction,
            entity_type: audit::AuditEntityType::StoragePolicy,
            entity_id: policy_id,
            entity_name: None,
        },
        || Some(storage_credential_oauth_audit_details(details)),
    )
    .await;
}

/// The writer connection, audit store and clock a storage credential token provider persists
/// through: its rotated tokens on `db`, its OAuth audit through `audit_logs`, token freshness and
/// refresh stamps from `clock`.
#[derive(Clone)]
pub struct OauthCredentialPersistence {
    /// The writer connection.
    pub(crate) db: sea_orm::DatabaseConnection,
    /// The audit log store on the same writer pool.
    pub(crate) audit_logs: aster_forge_audit::AuditLogStore,
    /// The process clock.
    pub(crate) clock: std::sync::Arc<dyn aster_forge_utils::time::Clock>,
}

impl OauthCredentialPersistence {
    /// The writer connection and audit store of a running node.
    pub fn of(state: &impl crate::runtime::StorageConnectorRuntimeState) -> Self {
        Self {
            db: state.writer_db().clone(),
            audit_logs: state.forge_stores().audit_logs.clone(),
            clock: state.forge_stores().clock.clone(),
        }
    }
}

/// Records a storage credential OAuth event from a connector's token provider, which has no
/// runtime state: one entry in its own transaction. Best effort: a failure is logged and the
/// provider's operation continues.
pub(crate) async fn write_storage_credential_oauth_audit(
    persistence: &OauthCredentialPersistence,
    user_id: i64,
    details: StorageCredentialOauthAuditDetails<'_>,
) {
    let ctx = AuditContext {
        user_id,
        ip_address: None,
        user_agent: None,
    };
    let input = audit::AuditLogInput {
        ctx: &ctx,
        action: AuditAction::AdminTriggerStorageAction,
        entity_type: AuditEntityType::StoragePolicy,
        entity_id: details.policy_id,
        entity_name: None,
    };
    let details = storage_credential_oauth_audit_details(details);
    let result = async {
        let txn = aster_forge_db::transaction::begin(&persistence.db).await?;
        audit::record_in(&persistence.audit_logs, &txn, input, Some(details)).await?;
        aster_forge_db::transaction::commit(txn).await?;
        Ok::<(), crate::errors::AsterError>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!("failed to write storage credential OAuth audit log: {error}");
    }
}
