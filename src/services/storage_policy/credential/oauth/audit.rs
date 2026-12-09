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

/// What a storage credential token provider persists through: its rotated tokens on `db`, its
/// OAuth audit through the node's best-effort `audit_writer`, token freshness and refresh stamps
/// from `clock`.
#[derive(Clone)]
pub struct OauthCredentialPersistence {
    /// The writer connection.
    pub(crate) db: sea_orm::DatabaseConnection,
    /// The node's best-effort audit writer, the one [`audit::log`] uses.
    pub(crate) audit_writer: std::sync::Arc<aster_forge_audit::AuditWriter>,
    /// The process clock.
    pub(crate) clock: aster_forge_db::clock::Clock,
}

impl OauthCredentialPersistence {
    /// The writer connection and audit writer of a running node.
    pub fn of(state: &impl SharedRuntimeState) -> Self {
        Self {
            db: state.writer_db().clone(),
            audit_writer: state.audit_writer().clone(),
            clock: state.forge_stores().clock.clone(),
        }
    }
}

/// Records a storage credential OAuth event from a connector's token provider through the
/// best-effort audit writer. A rejected record is logged and the provider's operation continues.
///
/// The provider has no runtime config, so the event is recorded whatever the runtime audit
/// settings say, as it was when the provider wrote the row directly.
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
    audit::record_prechecked(
        &persistence.audit_writer,
        &ctx,
        AuditAction::AdminTriggerStorageAction,
        AuditEntityType::StoragePolicy,
        details.policy_id,
        None,
        Some(storage_credential_oauth_audit_details(details)),
    )
    .await;
}
