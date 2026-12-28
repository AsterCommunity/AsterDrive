use aster_forge_audit::{AuditLogCreate, AuditRecordError, AuditWriter};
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
        .flush(
            tokio::time::Instant::now()
                .checked_add(AUDIT_FLUSH_TIMEOUT)
                .unwrap_or_else(tokio::time::Instant::now),
        )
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

/// Builds one audit request, minting the key that identifies this event across writer retries.
///
/// The key is random per call: callers never retry a best-effort event themselves, and the
/// writer reuses the key for every retry of the same queued batch.
pub(crate) fn audit_log_request(
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<serde_json::Value>,
) -> Result<AuditLogCreate, IdempotencyKeyError> {
    Ok(AuditLogCreate {
        idempotency_key: IdempotencyKey::parse(&uuid::Uuid::new_v4().to_string())?,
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

async fn record_prechecked(
    writer: &AuditWriter,
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<serde_json::Value>,
) {
    let request = match audit_log_request(ctx, action, entity_type, entity_id, entity_name, details)
    {
        Ok(request) => request,
        Err(error) => {
            tracing::warn!(?error, action = action.as_str(), "audit record key refused");
            return;
        }
    };

    // Best effort: a rejected record was never accepted; direct failures remain owned
    // by the writer. Neither case may fall back to a second, potentially duplicate write.
    if let Err(error) = writer.record(request).await {
        match error {
            AuditRecordError::Invalid { field, problem } => {
                tracing::warn!(
                    action = action.as_str(),
                    %field,
                    %problem,
                    "audit record rejected: invalid fields"
                );
            }
            AuditRecordError::Clock(problem) => {
                tracing::warn!(
                    action = action.as_str(),
                    %problem,
                    "audit record rejected: store clock read an unstorable time"
                );
            }
            AuditRecordError::NotRunning => {
                tracing::warn!(
                    action = action.as_str(),
                    "audit record rejected: writer not running"
                );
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
            AuditRecordError::DirectPending => {
                tracing::warn!(
                    action = action.as_str(),
                    "audit direct write not confirmed yet; record retained for reconciliation"
                );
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

    record_prechecked(
        state.audit_writer(),
        ctx,
        action,
        entity_type,
        entity_id,
        entity_name,
        details(),
    )
    .await;
}

/// Records a best-effort entry through an explicit writer and runtime config snapshot.
///
/// Used by components that hold only the audit writer and runtime config instead of the
/// shared application state (for example the mail outbox handler).
#[expect(
    clippy::too_many_arguments,
    reason = "the writer, config snapshot, audit context, action, entity identity and detail builder are the complete audit record"
)]
pub(crate) async fn log_with_writer<F>(
    writer: &AuditWriter,
    runtime_config: &RuntimeConfig,
    ctx: &AuditContext,
    action: AuditAction,
    entity_type: AuditEntityType,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: F,
) where
    F: FnOnce() -> Option<serde_json::Value>,
{
    if !should_record_with_config(runtime_config, action) {
        return;
    }

    record_prechecked(
        writer,
        ctx,
        action,
        entity_type,
        entity_id,
        entity_name,
        details(),
    )
    .await;
}

/// Writes an audit entry atomically in the caller's transaction.
///
/// Unlike the normal best-effort writer, this helper propagates persistence
/// errors so a product mutation can roll back when its audit contract is
/// explicitly part of the same atomic operation. The store dates and stores
/// the entry with `create_in`.
pub async fn log_with_transaction<S, F>(
    txn: &impl InTransaction,
    state: &S,
    input: AuditLogInput<'_>,
    details: F,
) -> crate::errors::Result<()>
where
    S: SharedRuntimeState,
    F: FnOnce() -> Option<serde_json::Value>,
{
    if !should_record_with_config(state.runtime_config(), input.action) {
        return Ok(());
    }
    let request = audit_log_request(
        input.ctx,
        input.action,
        input.entity_type,
        input.entity_id,
        input.entity_name,
        details(),
    )
    .map_err(|_| crate::errors::AsterError::internal_error("generate audit idempotency key"))?;
    let _created = state
        .audit_store()
        .create_in(txn, request)
        .await
        .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))?;
    Ok(())
}

/// Mandatory content-access evidence: never buffered or filtered by optional audit settings.
pub async fn log_required<S: SharedRuntimeState>(
    txn: &impl InTransaction,
    state: &S,
    input: AuditLogInput<'_>,
    details: serde_json::Value,
) -> crate::errors::Result<()> {
    let request = audit_log_request(
        input.ctx,
        input.action,
        input.entity_type,
        input.entity_id,
        input.entity_name,
        Some(details),
    )
    .map_err(|_| {
        audit_unavailable(input.action);
        crate::errors::auth_forbidden_with_code(
            crate::api::api_error_code::ApiErrorCode::AdminContentAuditUnavailable,
            "content access audit unavailable",
        )
    })?;
    let _created = state
        .audit_store()
        .create_in(txn, request)
        .await
        .map_err(|_| {
            audit_unavailable(input.action);
            crate::errors::auth_forbidden_with_code(
                crate::api::api_error_code::ApiErrorCode::AdminContentAuditUnavailable,
                "content access audit unavailable",
            )
        })?;
    Ok(())
}

fn audit_unavailable(action: AuditAction) {
    tracing::error!(
        action = action.as_str(),
        "required content access audit persistence failed"
    );
}
