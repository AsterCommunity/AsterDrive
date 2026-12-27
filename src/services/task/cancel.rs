//! Durable, scoped cooperative cancellation. Committed product mutations are retained.

use aster_forge_db::transaction;
use aster_forge_tasks::CancelOutcome;

use super::types::TaskInfo;
use crate::api::api_error_code::ApiErrorCode;
use crate::errors::{AsterError, Result};
use crate::runtime::TaskRuntimeState;
use crate::services::{
    ops::audit::{self, AuditContext},
    workspace::storage::WorkspaceStorageScope,
};

/// Requests cancellation of a task in `scope`, or returns it unchanged when a
/// cancellation was already requested. Committed product mutations are retained.
pub(crate) async fn request(
    state: &impl TaskRuntimeState,
    scope: WorkspaceStorageScope,
    id: i64,
    ctx: &AuditContext,
) -> Result<TaskInfo> {
    let view = state
        .task_queue()
        .find(id)
        .await?
        .ok_or_else(|| AsterError::record_not_found("task not found"))?;
    super::ensure_task_in_scope(state, &view, scope).await?;
    let kind = aster_drive_model::types::BackgroundTaskKind::from_wire(view.kind())
        .ok_or_else(|| AsterError::internal_error(format!("task #{id} has an unknown kind")))?;
    let scope_value = scope;
    let outcome = transaction::with_transaction(state.writer_db(), async |txn| {
        crate::services::workspace::scope::authorize_workspace_mutation_on(
            txn,
            scope_value,
            crate::services::workspace::scope::WorkspaceOperation::CancelTask,
            &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        )
        .await?;
        crate::services::workspace::scope::require_task_control_on(
            txn,
            scope_value.actor_user_id(),
            kind,
        )
        .await?;
        Ok::<_, AsterError>(state.task_queue().cancel_in(txn, id).await?)
    })
    .await?;
    let (task, notify) = match outcome {
        CancelOutcome::Requested(task) => (task, true),
        CancelOutcome::AlreadyRequested(task) => (task, false),
        CancelOutcome::Finished(_) => {
            return Err(AsterError::conflict("task has already finished")
                .with_api_error_code(ApiErrorCode::TaskCancelNotAllowed));
        }
        CancelOutcome::NotFound => {
            return Err(AsterError::record_not_found("task not found"));
        }
    };
    if notify {
        state.task_queue().wake();
    }
    let result = super::get_task_in_scope(state, scope, id).await?;
    if notify {
        audit::log_with_details(
            state,
            ctx,
            audit::AuditAction::TaskCancelRequested,
            audit::AuditEntityType::Task,
            Some(id),
            Some(&result.display_name),
            || {
                audit::details(audit::TaskCancelAuditDetails {
                    status: result.status.as_str().to_string(),
                    completed_changes_retained: true,
                })
            },
        )
        .await;
    }
    let _ = task;
    Ok(result)
}
