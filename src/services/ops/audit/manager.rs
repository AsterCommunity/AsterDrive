use aster_forge_audit::{AuditLogCreate, AuditLogStore, AuditWriter};
use aster_forge_db::transaction::InTransaction;
use aster_forge_utils::idempotency_key::{IdempotencyKey, IdempotencyKeyError};

use crate::config::RuntimeConfig;
use crate::runtime::SharedRuntimeState;
use aster_drive_model::types::{AuditAction, AuditEntityType};

use super::context::AuditContext;

pub const AUDIT_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Queries and exports must not present an incomplete buffer as a complete result.
pub async fn flush(state: &impl SharedRuntimeState) -> crate::errors::Result<()> {
    state
        .audit_writer()
        .flush(tokio::time::Instant::now() + AUDIT_FLUSH_TIMEOUT)
        .await
        .map_err(|_| {
            tracing::error!("audit flush failed; retained records require reconciliation");
            crate::errors::AsterError::internal_error("audit persistence is incomplete")
        })
}

/// Whether `action` falls in the configurable best-effort audit scope.
///
/// Workspace mutations are unconditionally mandatory and are recorded
/// through dedicated paths, so they are excluded here; every other action
/// additionally has to be covered by the runtime audit settings.
pub fn should_record<S: SharedRuntimeState>(state: &S, action: AuditAction) -> bool {
    !action.is_workspace_mutation() && state.runtime_config().should_record_audit_action(action)
}

/// Like [`should_record`], but evaluates the scope against an explicit
/// runtime config snapshot instead of the shared runtime state.
pub fn should_record_with_config(runtime_config: &RuntimeConfig, action: AuditAction) -> bool {
    !action.is_workspace_mutation() && runtime_config.should_record_audit_action(action)
}

/// Describes one audit entry to record: actor context, action, and target.
#[derive(Debug, Clone, Copy)]
pub struct AuditLogInput<'a> {
    /// Actor and request metadata captured for this operation.
    pub ctx: &'a AuditContext,
    /// Audit action being recorded.
    pub action: AuditAction,
    /// Type of the entity the action targets.
    pub entity_type: AuditEntityType,
    /// Id of the targeted entity, when it has a numeric identity.
    pub entity_id: Option<i64>,
    /// Display name of the targeted entity at the time of the action.
    pub entity_name: Option<&'a str>,
}

/// The request of one audited event. Its idempotency key is minted here, once per event: the
/// writer and the store retry the same request, never a fresh key.
fn audit_log_request(
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<serde_json::Value>,
) -> Result<AuditLogCreate, IdempotencyKeyError> {
    Ok(AuditLogCreate {
        idempotency_key: IdempotencyKey::parse(&format!("drive:{}", uuid::Uuid::now_v7()))?,
        user_id: ctx.user_id,
        action: action.as_str().to_string(),
        entity_type: entity_type.as_str().to_string(),
        entity_id,
        entity_name: entity_name.map(ToOwned::to_owned),
        details: details.map(|value| value.to_string()),
        ip_address: ctx.ip_address.clone(),
        user_agent: ctx.user_agent.clone(),
    })
}

/// Records a best-effort audit entry through `writer` without the action-scope check: the caller
/// has either passed it or records the action whatever the runtime audit settings say.
pub(crate) async fn record_prechecked(
    writer: &AuditWriter,
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<serde_json::Value>,
) {
    // Callers must pass the action-scope check before we allocate the DB model.
    let request = match audit_log_request(ctx, action, entity_type, entity_id, entity_name, details)
    {
        Ok(request) => request,
        Err(error) => {
            tracing::error!(action = action.as_str(), error = %error, "audit record key rejected");
            return;
        }
    };

    // Best effort: a rejected record was never accepted; direct failures remain owned
    // by the writer. Neither case may fall back to a second, potentially duplicate write.
    if let Err(error) = writer.record(request).await {
        use aster_forge_audit::AuditRecordError;
        match error {
            AuditRecordError::NotRunning => {
                tracing::warn!(
                    action = action.as_str(),
                    "audit record rejected: writer not running"
                );
            }
            AuditRecordError::Invalid { .. } => {
                tracing::warn!(
                    action = action.as_str(),
                    "audit record rejected: invalid fields"
                );
            }
            AuditRecordError::Clock(problem) => {
                tracing::error!(action = action.as_str(), problem = ?problem,
                    "audit record rejected: the clock gives a time no backend stores");
            }
            AuditRecordError::Full => {
                tracing::warn!(
                    action = action.as_str(),
                    "audit record rejected: writer full"
                );
            }
            AuditRecordError::DirectFailed(failure) => {
                tracing::error!(action = action.as_str(), class = ?failure.class,
                    "audit direct write failed; record retained for reconciliation");
            }
        }
    }
}

/// Records a best-effort audit entry through the background audit writer.
///
/// The entry is dropped without effect when [`should_record`] rejects the
/// action; rejection by the writer (not running, invalid, or full) is logged
/// and swallowed, and direct failures are retained for reconciliation. The
/// caller's operation is never rolled back by this path.
pub async fn log<S: SharedRuntimeState>(
    state: &S,
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<serde_json::Value>,
) {
    if !should_record(state, action) {
        return;
    }

    record_prechecked(
        state.audit_writer(),
        ctx,
        action,
        entity_type,
        entity_id,
        entity_name,
        details,
    )
    .await;
}

/// Records a best-effort audit entry through `writer`, for callers that hold the writer and a
/// runtime config snapshot instead of the shared runtime state.
///
/// Applies the same action-scope filter as [`should_record_with_config`]; a rejected record is
/// logged and dropped, leaving the caller's operation untouched.
pub async fn log_with_writer_and_config<F>(
    writer: &AuditWriter,
    runtime_config: &RuntimeConfig,
    input: AuditLogInput<'_>,
    details: F,
) where
    F: FnOnce() -> Option<serde_json::Value>,
{
    if !should_record_with_config(runtime_config, input.action) {
        return;
    }

    let details = details();
    record_prechecked(
        writer,
        input.ctx,
        input.action,
        input.entity_type,
        input.entity_id,
        input.entity_name,
        details,
    )
    .await;
}

/// Writes audit details in the caller's transaction, when the runtime audit
/// settings record `input.action`.
///
/// Unlike the normal best-effort writer, this helper propagates persistence
/// errors so a product mutation can roll back when its audit contract is
/// explicitly part of the same atomic operation.
pub async fn log_with_transaction<F>(
    store: &AuditLogStore,
    txn: &impl InTransaction,
    runtime_config: &RuntimeConfig,
    input: AuditLogInput<'_>,
    details: F,
) -> crate::errors::Result<()>
where
    F: FnOnce() -> Option<serde_json::Value>,
{
    if !should_record_with_config(runtime_config, input.action) {
        return Ok(());
    }
    record_in(store, txn, input, details()).await
}

/// Writes one audit entry in the caller's transaction whatever the runtime audit settings say:
/// security evidence that must commit or roll back with the mutation it describes.
pub async fn record_in(
    store: &AuditLogStore,
    txn: &impl InTransaction,
    input: AuditLogInput<'_>,
    details: Option<serde_json::Value>,
) -> crate::errors::Result<()> {
    let request = audit_log_request(
        input.ctx,
        input.action,
        input.entity_type,
        input.entity_id,
        input.entity_name,
        details,
    )?;
    match store.create_in(txn, request).await? {
        // A replay of the same key finds the row its first attempt wrote: recorded either way.
        aster_forge_audit::AuditLogCreateOutcome::Created(_)
        | aster_forge_audit::AuditLogCreateOutcome::AlreadyPresent(_) => Ok(()),
    }
}

/// Like [`log`], but builds the details payload lazily via `details`.
///
/// Serialization runs only after the action-scope check passes, so filtered
/// actions never pay for building their details.
pub async fn log_with_details<S, F>(
    state: &S,
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: F,
) where
    S: SharedRuntimeState,
    F: FnOnce() -> Option<serde_json::Value>,
{
    if !should_record(state, action) {
        return;
    }

    let details = details();
    record_prechecked(
        state.audit_writer(),
        ctx,
        action,
        entity_type,
        entity_id,
        entity_name,
        details,
    )
    .await;
}

/// Mandatory content-access evidence: never buffered or filtered by optional audit settings.
pub async fn log_required(
    store: &AuditLogStore,
    txn: &impl InTransaction,
    input: AuditLogInput<'_>,
    details: serde_json::Value,
) -> crate::errors::Result<()> {
    record_in(store, txn, input, Some(details))
        .await
        .map_err(|_| {
            tracing::error!(
                action = input.action.as_str(),
                "required content access audit persistence failed"
            );
            crate::errors::auth_forbidden_with_code(
                crate::api::api_error_code::ApiErrorCode::AdminContentAuditUnavailable,
                "content access audit unavailable",
            )
        })?;
    Ok(())
}
